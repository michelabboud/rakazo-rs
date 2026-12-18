//! Types for asking a bot's model outside a run (MOD-13 builds on them).
//!
//! TS origins: `AgentRunModel` (`agent_runtime.rs`), `AbortSignal` and
//! `BoxFuture` (`types.rs`). No `Debug` or `Serialize` on `BotModel`:
//! it carries secrets.

use crate::agent_runtime::{AgentRunModel, UsageOperationKind};
use crate::types::{AbortSignal, BoxFuture};

/// Who a bot-model question is opened for.
#[derive(Clone)]
pub struct AskScope {
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
}

/// The model a bot uses outside a run, opened for `user_id`.
/// Never log or store it.
#[derive(Clone)]
pub struct BotModel {
    pub model: AgentRunModel,
    /// Saved context window, else the card's.
    pub context_window: Option<u64>,
    /// Saved output limit, else the card's.
    pub max_output: Option<u64>,
}

impl BotModel {
    /// Secret values this model carries: key, token and header values.
    /// Empty ones are left out.
    pub fn secret_values(&self) -> Vec<String> {
        let mut values = Vec::new();
        if let Some(api_key) = &self.model.api_key
            && !api_key.is_empty()
        {
            values.push(api_key.clone());
        }
        if let Some(oauth) = &self.model.oauth
            && let Some(credential) = &oauth.credential
        {
            if !credential.access.is_empty() {
                values.push(credential.access.clone());
            }
            if !credential.refresh.is_empty() {
                values.push(credential.refresh.clone());
            }
        }
        for value in self.model.headers.values() {
            if !value.is_empty() {
                values.push(value.clone());
            }
        }
        values
    }

    /// Provider and base address: input of the recipient rule.
    pub fn recipient(&self) -> (&str, Option<&str>) {
        (&self.model.provider, self.model.base_url.as_deref())
    }
}

/// One question without history or tools.
pub struct Ask {
    /// Also the run id and thread id of the call.
    pub operation_id: String,
    pub kind: UsageOperationKind,
    pub instructions: String,
    pub prompt: String,
    /// `None` means the model's own limit.
    pub max_output: Option<u64>,
    pub thinking_off: bool,
}

/// Why asking failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskError {
    /// Nothing configured, or only the scripted runtime.
    NoModel,
    /// Final; the text may be shown to the person.
    Refused(String),
    /// May work later; sanitised, for the log.
    Temporary(String),
    Cancelled,
}

/// Opens a bot's model and asks it one question.
pub trait AskModel: Send + Sync {
    fn scripted(&self) -> bool;
    fn bot_model<'a>(
        &'a self,
        scope: &'a AskScope,
        signal: AbortSignal,
    ) -> BoxFuture<'a, Result<BotModel, AskError>>;
    /// One request without history and tools. The text may be empty.
    /// Usage is stored before this returns.
    fn ask<'a>(
        &'a self,
        scope: &'a AskScope,
        model: &'a BotModel,
        ask: Ask,
        signal: AbortSignal,
    ) -> BoxFuture<'a, Result<String, AskError>>;
}
