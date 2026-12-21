//! Assemble a worker turn from its durable conversation.

mod blocks;
mod history;
mod instructions;

pub(crate) use instructions::current_time_plain;
mod model_settings;
mod pg;
mod reply;

use chrono::{DateTime, Utc};
use rakazo_adapters::AgentRunRequest;
use rakazo_auth::content_crypto::CIPHERTEXT_PREFIX;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::content_read::ContentReadError;

use crate::run_store::{RunRecord, RunStore};

use history::{HistoryReach, Message, assemble_history, neutralize_labels, person_label};
use instructions::{
    InstructionContext, Profile, current_time, instructions, late_routine_note, routine_note,
    shared_note,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ContextError {
    #[error("conversation context storage failed")]
    Storage,
    #[error("run is outside its conversation scope")]
    Scope,
    #[error(transparent)]
    Cancelled(#[from] Cancellation),
    #[error("The originating conversation no longer authorizes this task.")]
    OriginUnauthorized,
    #[error("stored conversation data could not be read")]
    Row,
    #[error(
        "The saved model settings could not be read. Reconnect the model provider in Settings."
    )]
    ModelSettings,
    #[error(transparent)]
    Content(#[from] ContentReadError),
}

impl From<sqlx::Error> for ContextError {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::ColumnDecode { .. }
            | sqlx::Error::ColumnNotFound(_)
            | sqlx::Error::ColumnIndexOutOfBounds { .. }
            | sqlx::Error::Decode(_) => Self::Row,
            _ => Self::Storage,
        }
    }
}

impl ContextError {
    pub(crate) fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Storage | Self::Content(ContentReadError::Storage)
        )
    }

    pub(crate) fn class(&self) -> &'static str {
        match self {
            Self::Storage | Self::Content(ContentReadError::Storage) => "conversation_storage",
            Self::Scope => "conversation_scope",
            Self::Cancelled(reason) => reason.class(),
            Self::OriginUnauthorized => "run_origin_unauthorized",
            Self::Row => "conversation_data",
            Self::ModelSettings => "model_settings_unreadable",
            Self::Content(ContentReadError::MissingKeyRing) => "content_keyring_missing",
            Self::Content(ContentReadError::Unreadable) => "content_unreadable",
        }
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum Cancellation {
    #[error("This space is paused")]
    SpacePaused,
    #[error("Space deletion is already in progress")]
    SpaceDeleted,
    #[error("This account is deactivated")]
    AccountDeactivated,
    #[error("You are no longer a member of this space")]
    FormerMember,
}

impl Cancellation {
    fn from_class(class: &str) -> Result<Self, ContextError> {
        match class {
            "space_paused" => Ok(Self::SpacePaused),
            "space_deleted" => Ok(Self::SpaceDeleted),
            "account_deactivated" => Ok(Self::AccountDeactivated),
            "former_member" => Ok(Self::FormerMember),
            _ => Err(ContextError::Row),
        }
    }

    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::SpacePaused => "space_paused",
            Self::SpaceDeleted => "space_deleted",
            Self::AccountDeactivated => "account_deactivated",
            Self::FormerMember => "former_member",
        }
    }
}

struct Turn {
    prompt: String,
    source_id: Option<String>,
    source_reply: Option<String>,
    source_is_user: bool,
    profile: Option<Profile>,
    saved_thread: bool,
    model: Option<(String, String)>,
    /// The space owner's locked model (TOOL-39 step C);
    /// `None` when the space locks none.
    model_lock: Option<(String, String)>,
    model_limits: model_settings::Limits,
    bot_id: String,
    /// The proved origin run for a delegated run
    /// (TOOL-39); `None` otherwise.
    origin_run_id: Option<String>,
    /// Start-of-run facts (TOOL-39 step B).
    facts: Option<crate::run_tools::facts::RunFacts>,
    trigger: String,
    requester: Option<String>,
    timezone: Option<String>,
    from_owner: bool,
    non_owner_chat: bool,
    private_chat: bool,
    outside: bool,
    named_speakers: bool,
    group_name: Option<String>,
    members: Vec<String>,
    reach: HistoryReach,
    routine: Option<RoutineTurn>,
    historical_summary: Option<(String, i32)>,
    messages: Vec<Message>,
    steering: Vec<String>,
    /// The tool-registry scope (TOOL-1); `None` on the
    /// prompt-only and memory paths.
    tool_scope: Option<crate::run_tools::context::RunToolScope>,
}

struct RoutineTurn {
    name: Option<String>,
    last: bool,
    lateness: Option<(DateTime<Utc>, String)>,
}

impl Turn {
    fn prompt_only(prompt: String) -> Self {
        Self {
            prompt,
            source_id: None,
            source_reply: None,
            source_is_user: false,
            profile: None,
            saved_thread: false,
            model: None,
            model_lock: None,
            model_limits: model_settings::Limits::default(),
            bot_id: String::new(),
            origin_run_id: None,
            facts: None,
            trigger: String::new(),
            requester: None,
            timezone: None,
            from_owner: false,
            non_owner_chat: false,
            private_chat: false,
            outside: false,
            named_speakers: false,
            group_name: None,
            members: Vec::new(),
            reach: HistoryReach::None,
            routine: None,
            historical_summary: None,
            messages: Vec::new(),
            steering: Vec::new(),
            tool_scope: None,
        }
    }

    fn populate(self, request: &mut AgentRunRequest, now: DateTime<Utc>) {
        request.source_message_id = self.source_id;
        if let Some((provider, id)) = self.model
            && request.model.provider.is_empty()
            && request.model.id.is_empty()
        {
            request.model.provider = provider;
            request.model.id = id;
        }
        self.model_limits.apply(&mut request.model);
        let Some(profile) = self.profile else {
            request.prompt = self.prompt;
            return;
        };

        let summary = self
            .historical_summary
            .as_ref()
            .map(|(text, _)| text.as_str());
        let cursor = self.historical_summary.as_ref().map(|(_, seq)| *seq);
        let mut history = assemble_history(
            &self.messages,
            &self.bot_id,
            self.named_speakers,
            self.reach,
            summary,
            cursor,
        );
        // Old mirrors might have a thread without a source-message link.
        if request.source_message_id.is_none()
            && matches!(self.trigger.as_str(), "user" | "api" | "messaging")
            && let Some(duplicate) = history.messages.iter().rposition(|row| {
                row.role == rakazo_adapters::HistoryRole::User
                    && row.id.is_some()
                    && row.content == self.prompt
            })
        {
            history.messages.remove(duplicate);
        }
        request.instructions = instructions(InstructionContext {
            profile: &profile,
            trigger: &self.trigger,
            non_owner_chat: self.non_owner_chat,
            group_name: self.group_name.as_deref(),
            external_chat: self.outside,
            named_speakers: self.named_speakers,
            shared_space: self.members.len() > 1,
            historical_summary: history.used_summary,
        });
        request.history = history.messages;
        request.recent_routine_history = self.reach == HistoryReach::Recent;
        request.prompt_speaker = (self.named_speakers
            && (matches!(self.trigger.as_str(), "user" | "api")
                || self.trigger == "follow_up" && self.source_is_user))
            .then(|| {
                let name = (self.members.len() > 1)
                    .then_some(self.requester.as_deref())
                    .flatten();
                person_label(name.unwrap_or_default())
            });

        let scheduled = self.routine.as_ref().map(|routine| {
            routine_note(
                routine.name.as_deref(),
                request.recent_routine_history,
                routine.last,
            )
        });
        let late = self
            .routine
            .and_then(|routine| routine.lateness)
            .map(|(due, zone)| late_routine_note(due, now, &zone));
        let shared = shared_note(&self.members, self.requester.as_deref(), self.private_chat);
        let time = current_time(
            now,
            self.timezone.as_deref(),
            history.previous,
            self.from_owner
                && self.requester.is_some()
                && matches!(
                    self.trigger.as_str(),
                    "user" | "api" | "follow_up" | "call_end" | "messaging"
                ),
        );
        let base =
            (self.trigger != "reaction" || self.source_reply.is_none()).then_some(self.prompt);
        request.prompt = [self.source_reply, scheduled, base, Some(time), late, shared]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if self.named_speakers {
            request.prompt = neutralize_labels(&request.prompt);
        }
        if !self.steering.is_empty() {
            request.prompt.push_str("\n\nAdditional user context:\n");
            let lines = self.steering.into_iter().map(|text| {
                let text = if self.named_speakers { neutralize_labels(&text) } else { text };
                let note = format!("The person sent this while you were working:\n\n{text}\n\nTake it into account and continue the task.");
                match &request.prompt_speaker {
                    Some(speaker) => format!("[{speaker}]: {note}"),
                    None => note,
                }
            }).collect::<Vec<_>>().join("\n");
            request.prompt.push_str(&lines);
        }
    }
}

pub(crate) struct PreparedRun {
    pub(crate) request: AgentRunRequest,
    /// The thread row exists, so the reply is saved there.
    pub(crate) saved_thread: bool,
    /// The tool registry scope (TOOL-1); `None` in memory
    /// mode and on prompt-only turns.
    pub(crate) tool_scope: Option<crate::run_tools::context::RunToolScope>,
    /// The proved origin run for a delegated run
    /// (TOOL-39); `None` otherwise.
    pub(crate) origin_run_id: Option<String>,
    /// Start-of-run facts (TOOL-39 step B); `None` on
    /// prompt-only and memory paths.
    pub(crate) facts: Option<crate::run_tools::facts::RunFacts>,
    /// The space owner's locked model (TOOL-39 step C),
    /// applied over the record model; dispatch fails a
    /// saved turn pinned to another model before the model.
    pub(crate) model_lock: Option<(String, String)>,
}

pub(crate) async fn prepare(
    store: &RunStore,
    record: &RunRecord,
    ring: Option<&ContentKeyRing>,
    computers: Option<&dyn rakazo_adapters::paired_computer::UserDeviceGateway>,
    user_cloud_agents: Option<&dyn rakazo_adapters::cloud_agents::UserCloudAgents>,
) -> Result<PreparedRun, ContextError> {
    let turn = match store {
        RunStore::Pg(store) => {
            let key = std::env::var("ENCRYPTION_KEY").ok();
            // TOOL-26: the user's own cloud-agent
            // connection may start work for this run.
            // Probed before the load transaction
            // opens; the loader only reads the flag.
            let seam_configured = match user_cloud_agents {
                Some(seam) => {
                    let ids =
                        sqlx::query("SELECT space_id, user_id FROM rakazo_runs WHERE run_id = $1")
                            .bind(&record.run_id)
                            .fetch_optional(store.pool())
                            .await;
                    match ids {
                        Ok(Some(row)) => {
                            use sqlx::Row as _;
                            let actor = rakazo_adapters::cloud_agents::CloudAgentActor {
                                space_id: row.get("space_id"),
                                user_id: row.get("user_id"),
                                bot_ids: None,
                            };
                            seam.for_actor(&actor).await.is_some()
                        }
                        _ => false,
                    }
                }
                None => false,
            };
            pg::load(
                store.pool(),
                record,
                ring,
                key.as_deref(),
                computers,
                seam_configured,
            )
            .await?
        }
        RunStore::Memory(_) => {
            if record.prompt.starts_with(CIPHERTEXT_PREFIX) {
                return Err(ContextError::Content(ContentReadError::MissingKeyRing));
            }
            tracing::debug!(run_id = %record.run_id, class = "canonical_thread_unavailable_in_memory", "using the run prompt");
            Turn::prompt_only(record.prompt.clone())
        }
    };
    let mut request = AgentRunRequest {
        run_id: record.run_id.clone(),
        bot_id: record.bot_id.clone(),
        thread_id: record.thread_id.clone(),
        script: record.script.clone(),
        ..Default::default()
    };
    if let (Some(provider), Some(model_id)) = (&record.model_provider, &record.model_id) {
        request.model.provider = provider.clone();
        request.model.id = model_id.clone();
    }
    let saved_thread = turn.saved_thread;
    let tool_scope = turn.tool_scope.clone();
    let origin_run_id = turn.origin_run_id.clone();
    let facts = turn.facts.clone();
    let model_lock = turn.model_lock.clone();
    turn.populate(&mut request, Utc::now());
    if let Some((provider, id)) = &model_lock {
        request.model.provider = provider.clone();
        request.model.id = id.clone();
    }
    Ok(PreparedRun {
        request,
        saved_thread,
        tool_scope,
        origin_run_id,
        facts,
        model_lock,
    })
}

#[cfg(test)]
mod tests;
