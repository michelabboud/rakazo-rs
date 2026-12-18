//! The offline emulator provider (TOOL-24): the
//! real Cursor adapter's behavior over an
//! in-process wire state — agent and run lifecycle
//! (CREATING, RUNNING, terminal, ARCHIVED),
//! documented error statuses, and post-commit
//! transport faults. TS source:
//! `cloud-agent-emulator.ts`. Where TS injects a
//! fake `fetch`, this provider drives the same
//! state machine directly; the outcomes at the
//! provider interface are the same.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use super::cursor::{SnapshotInput, cursor_agent_id, handle_snapshot};
use super::{
    CloudAgentCapabilities, CloudAgentError, CloudAgentInfo, CloudAgentProvider,
    CloudAgentStatus, CloudCallContext, LaunchRequest, RejectReason, ReplyRequest,
    RetryReason, Snapshot,
};

const EMULATOR_KEY: &str = "fake-key";

#[derive(Clone, Debug)]
struct WireRun {
    id: String,
    status: String,
}

#[derive(Clone, Debug)]
struct WireAgent {
    id: String,
    name: String,
    repository: Option<String>,
    auto_create_pr: bool,
    archived: bool,
    latest_run_id: String,
    runs: Vec<WireRun>,
    running_gets: usize,
    branch: Option<String>,
    pr_url: Option<String>,
}

#[derive(Debug)]
struct EmulatorState {
    agents: HashMap<String, WireAgent>,
    sequence: usize,
    api_key: String,
    stale_latest_run_id: Option<String>,
    lose_next_launch_response: bool,
    lose_next_reply_response: bool,
    fail_next_request: Option<u16>,
    cancel_pending: bool,
}

impl Default for EmulatorState {
    fn default() -> Self {
        Self {
            agents: HashMap::new(),
            sequence: 0,
            api_key: EMULATOR_KEY.to_owned(),
            stale_latest_run_id: None,
            lose_next_launch_response: false,
            lose_next_reply_response: false,
            fail_next_request: None,
            cancel_pending: false,
        }
    }
}

/// The emulator provider: offline in every space.
pub struct EmulatorCloudAgentProvider {
    state: Mutex<EmulatorState>,
    auto_finish_after_gets: Option<usize>,
}

impl Default for EmulatorCloudAgentProvider {
    fn default() -> Self {
        Self {
            state: Mutex::new(EmulatorState::default()),
            auto_finish_after_gets: Some(2),
        }
    }
}

impl EmulatorCloudAgentProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Finish a run after that many reads; `None`
    /// leaves it to `complete`. (`autoFinishAfterGets`
    /// in TS; read count of the latest run.)
    pub fn with_auto_finish_after_gets(mut self, gets: Option<usize>) -> Self {
        self.auto_finish_after_gets = gets;
        self
    }

    /// The only key accepted; change it to emulate
    /// a revoked key (TS `apiKey`).
    pub fn set_api_key(&self, key: impl Into<String>) {
        if let Ok(mut state) = self.state.lock() {
            state.api_key = key.into();
        }
    }

    pub fn set_stale_latest_run_id(&self, run_id: Option<String>) {
        if let Ok(mut state) = self.state.lock() {
            state.stale_latest_run_id = run_id;
        }
    }

    pub fn set_lose_next_launch_response(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.lose_next_launch_response = true;
        }
    }

    pub fn set_lose_next_reply_response(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.lose_next_reply_response = true;
        }
    }

    pub fn set_fail_next_request(&self, status: u16) {
        if let Ok(mut state) = self.state.lock() {
            state.fail_next_request = Some(status);
        }
    }

    pub fn set_cancel_pending(&self, pending: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.cancel_pending = pending;
        }
    }

    /// How many runs the agent has had.
    pub fn run_count(&self, id: &str) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.agents.get(id).map(|agent| agent.runs.len()))
            .unwrap_or(0)
    }

    /// Forget the agent entirely (the wire 404s).
    pub fn remove_agent(&self, id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.agents.remove(id);
        }
    }

    pub fn agent_count(&self) -> usize {
        self.state.lock().map(|state| state.agents.len()).unwrap_or(0)
    }

    /// Finish the latest run, minting its branch
    /// and (with a repository and auto-PR) its PR
    /// address exactly as the wire emulator does.
    pub fn complete(&self, id: &str, failed: bool, pr_url: Option<String>) {
        self.set_run_status(id, if failed { "ERROR" } else { "FINISHED" });
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let Some(agent) = state.agents.get_mut(id) else {
            return;
        };
        agent.branch = Some("emulator/task".to_owned());
        agent.pr_url = pr_url.or_else(|| {
            if agent.auto_create_pr {
                agent.repository.as_ref().map(|repo| {
                    format!("{}/pull/1", repo.strip_suffix(".git").unwrap_or(repo))
                })
            } else {
                None
            }
        });
    }

    /// Set the latest run to any wire status,
    /// including ones the adapter does not know.
    pub fn set_run_status(&self, id: &str, status: &str) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let Some(agent) = state.agents.get_mut(id) else {
            return;
        };
        let latest = agent.latest_run_id.clone();
        if let Some(run) = agent.runs.iter_mut().find(|run| run.id == latest) {
            run.status = status.to_owned();
        }
    }

    /// Archived agents accept no new runs.
    pub fn archive(&self, id: &str) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        if let Some(agent) = state.agents.get_mut(id) {
            agent.archived = true;
        }
    }
}

fn active(status: &str) -> bool {
    matches!(status, "CREATING" | "RUNNING")
}

impl EmulatorCloudAgentProvider {
    /// The injected fault for the next request, if
    /// any: a changed key refuses every call as a
    /// credential failure; `fail_next_request`
    /// answers one status once (the provider never
    /// sees the body). Returns the error to answer.
    fn gate(state: &mut EmulatorState) -> Result<(), CloudAgentError> {
        if state.api_key != EMULATOR_KEY {
            return Err(CloudAgentError::retry_later(RetryReason::Credential, None));
        }
        if let Some(status) = state.fail_next_request.take() {
            return Err(match status {
                404 => CloudAgentError::rejected(RejectReason::NotFound),
                400 | 409 | 422 => CloudAgentError::rejected(RejectReason::Invalid),
                401 | 403 => CloudAgentError::retry_later(RetryReason::Credential, None),
                429 => CloudAgentError::retry_later(
                    RetryReason::RateLimited,
                    Some(Duration::from_secs(30)),
                ),
                _ => CloudAgentError::Unclear,
            });
        }
        Ok(())
    }

    fn snapshot(agent: &WireAgent, run: &WireRun) -> Snapshot {
        handle_snapshot(SnapshotInput {
            agent_id: &agent.id,
            agent_name: Some(&agent.name),
            agent_url: Some(&format!("https://cursor.com/agents/{}", agent.id)),
            agent_archived: agent.archived,
            run_status: &run.status,
            run_id: &run.id,
            branch: agent.branch.clone(),
            pr_url: agent.pr_url.clone(),
        })
    }

    fn newest(agent: &WireAgent) -> Option<&WireRun> {
        agent.runs.last()
    }

    fn start_run(state: &mut EmulatorState, agent: &mut WireAgent) -> WireRun {
        state.sequence += 1;
        let run = WireRun {
            id: format!("run-{}", state.sequence),
            status: "CREATING".to_owned(),
        };
        agent.latest_run_id = run.id.clone();
        agent.running_gets = 0;
        agent.runs.push(run.clone());
        run
    }

    fn get_newest(&self, id: &str) -> Result<Snapshot, CloudAgentError> {
        let mut state = self.state.lock().map_err(|_| CloudAgentError::Unclear)?;
        Self::gate(&mut state)?;
        let agent = state
            .agents
            .get(id)
            .ok_or(CloudAgentError::rejected(RejectReason::NotFound))?;
        let run = Self::newest(agent)
            .ok_or(CloudAgentError::rejected(RejectReason::NotFound))?;
        Ok(Self::snapshot(agent, run))
    }

    fn get_run(&self, id: &str, run_id: &str) -> Result<Snapshot, CloudAgentError> {
        let mut state = self.state.lock().map_err(|_| CloudAgentError::Unclear)?;
        Self::gate(&mut state)?;
        let limit = self.auto_finish_after_gets;
        let agent = state
            .agents
            .get_mut(id)
            .ok_or(CloudAgentError::rejected(RejectReason::NotFound))?;
        let agent_id = agent.id.clone();
        let agent_name = agent.name.clone();
        let archived = agent.archived;
        let branch = agent.branch.clone();
        let pr_url = agent.pr_url.clone();
        let run = agent
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .ok_or(CloudAgentError::rejected(RejectReason::NotFound))?;
        if run.status == "CREATING" {
            run.status = "RUNNING".to_owned();
        } else if active(&run.status)
            && let Some(limit) = limit
        {
            agent.running_gets += 1;
            if agent.running_gets >= limit {
                run.status = "FINISHED".to_owned();
            }
        }
        let _ = agent_id;
        Ok(handle_snapshot(SnapshotInput {
            agent_id: id,
            agent_name: Some(&agent_name),
            agent_url: Some(&format!("https://cursor.com/agents/{id}")),
            agent_archived: archived,
            run_status: &run.status,
            run_id: &run.id,
            branch,
            pr_url,
        }))
    }
}

#[async_trait]
impl CloudAgentProvider for EmulatorCloudAgentProvider {
    fn describe(&self) -> CloudAgentInfo {
        CloudAgentInfo {
            id: "emulator".to_owned(),
            contract_version: "1",
            adapter_version: "0.1.0",
            capabilities: CloudAgentCapabilities {
                launch: true,
                reply: true,
                cancel: true,
                offline: true,
            },
        }
    }

    async fn launch(
        &self,
        request: &LaunchRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        let id = cursor_agent_id(&request.idempotency_key);
        {
            let mut state = self.state.lock().map_err(|_| CloudAgentError::Unclear)?;
            Self::gate(&mut state)?;
            if state.agents.contains_key(&id) {
                // 409 on create: the provider reads
                // the duplicate back instead.
                drop(state);
                return self.get_newest(&id);
            }
            if request.prompt.trim().is_empty() {
                return Err(CloudAgentError::rejected(RejectReason::Invalid));
            }
            let name = first_line(&request.prompt);
            let mut agent = WireAgent {
                id: id.clone(),
                name,
                repository: request.repository.clone(),
                auto_create_pr: request.open_pr.unwrap_or(false),
                archived: false,
                latest_run_id: String::new(),
                runs: Vec::new(),
                running_gets: 0,
                branch: None,
                pr_url: None,
            };
            let run = Self::start_run(&mut state, &mut agent);
            let snapshot = Self::snapshot(&agent, &run);
            state.agents.insert(id.clone(), agent);
            if state.lose_next_launch_response {
                state.lose_next_launch_response = false;
                return Err(CloudAgentError::Unclear);
            }
            Ok(snapshot)
        }
    }

    async fn get(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        match run {
            None => self.get_newest(id),
            Some(run_id) => self.get_run(id, run_id),
        }
    }

    async fn reply(
        &self,
        id: &str,
        request: &ReplyRequest,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        let mut state = self.state.lock().map_err(|_| CloudAgentError::Unclear)?;
        Self::gate(&mut state)?;
        let EmulatorState {
            sequence,
            agents,
            lose_next_reply_response,
            ..
        } = &mut *state;
        let agent = agents
            .get_mut(id)
            .ok_or(CloudAgentError::rejected(RejectReason::NotFound))?;
        if agent.archived {
            return Err(CloudAgentError::rejected(RejectReason::Expired));
        }
        let busy = agent
            .runs
            .last()
            .is_some_and(|run| active(&run.status));
        if busy {
            return Err(CloudAgentError::Unclear);
        }
        if request.prompt.trim().is_empty() {
            return Err(CloudAgentError::rejected(RejectReason::Invalid));
        }
        *sequence += 1;
        let run = WireRun {
            id: format!("run-{sequence}"),
            status: "CREATING".to_owned(),
        };
        agent.latest_run_id = run.id.clone();
        agent.running_gets = 0;
        agent.runs.push(run.clone());
        if *lose_next_reply_response {
            *lose_next_reply_response = false;
            return Err(CloudAgentError::Unclear);
        }
        Ok(Self::snapshot(agent, &run))
    }

    async fn cancel(
        &self,
        id: &str,
        run: Option<&str>,
        cx: &CloudCallContext,
    ) -> Result<Snapshot, CloudAgentError> {
        if cx.signal.is_aborted() {
            return Err(CloudAgentError::Unclear);
        }
        let snapshot = self.get(id, run, cx).await?;
        if snapshot.status != CloudAgentStatus::Running {
            return Ok(snapshot);
        }
        let latest = snapshot.latest_run_id.clone().unwrap_or_default();
        {
            let mut state = self.state.lock().map_err(|_| CloudAgentError::Unclear)?;
            Self::gate(&mut state)?;
            let cancel_pending = state.cancel_pending;
            if let Some(agent) = state.agents.get_mut(id)
                && let Some(target) =
                    agent.runs.iter_mut().find(|item| item.id == latest)
                && active(&target.status)
                && !cancel_pending
            {
                target.status = "CANCELLED".to_owned();
            }
        }
        self.get_run(id, &latest)
    }
}

fn first_line(prompt: &str) -> String {
    let line = prompt.split(['\n', '\r']).next().unwrap_or_default();
    line.chars().take(80).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_agents::{LaunchRequest, ReplyRequest};

    fn cx() -> CloudCallContext {
        CloudCallContext::new("op", "space", "user", "bot")
    }

    fn launch(key: &str, prompt: &str) -> LaunchRequest {
        LaunchRequest {
            idempotency_key: key.to_owned(),
            prompt: prompt.to_owned(),
            repository: None,
            images: Vec::new(),
            open_pr: None,
        }
    }

    #[tokio::test]
    async fn launch_replays_and_finishes() {
        let provider = EmulatorCloudAgentProvider::default();
        let first = provider.launch(&launch("k1", "Fix it"), &cx()).await.expect("launch");
        assert_eq!(first.status, CloudAgentStatus::Running);
        let again = provider.launch(&launch("k1", "Fix it"), &cx()).await.expect("replay");
        assert_eq!(again.id, first.id);
        assert_eq!(provider.agent_count(), 1);
        let run_id = first.latest_run_id.clone().expect("run");
        // CREATING -> RUNNING on first specific read,
        // finished after two more (default limit 2).
        let _ = provider.get(&first.id, Some(&run_id), &cx()).await.expect("get1");
        let _ = provider.get(&first.id, Some(&run_id), &cx()).await.expect("get2");
        let done = provider.get(&first.id, Some(&run_id), &cx()).await.expect("get3");
        assert_eq!(done.status, CloudAgentStatus::Finished);
    }

    #[tokio::test]
    async fn reply_busy_and_cancel() {
        let provider = EmulatorCloudAgentProvider::default();
        let launched = provider.launch(&launch("k", "Do"), &cx()).await.expect("launch");
        let reply = ReplyRequest { prompt: "again".to_owned(), images: Vec::new() };
        assert_eq!(
            provider.reply(&launched.id, &reply, &cx()).await,
            Err(CloudAgentError::Unclear)
        );
        let cancelled = provider.cancel(&launched.id, None, &cx()).await.expect("cancel");
        assert_eq!(cancelled.status, CloudAgentStatus::Cancelled);
    }
}
