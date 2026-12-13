//! Initial text transcript and budget for the OpenAI-compatible Pi runtime.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::agent_runtime::{AgentContextStrategy, AgentRunRequest, HistoryRole};
use crate::context::{
    CONVERSATION_START, ContextBudget, ContextMessage, ContextSelectionError,
    ContextSelectionOptions, select_context,
};

/// Same conservative window used for an unreported model in meeting answers.
const UNKNOWN_CONTEXT_WINDOW: u64 = 16_384;
const LOCAL_CONTEXT_WINDOW: u64 = 32_768;
const DEFAULT_COMPLETION_TOKENS: u32 = 4_096;
const INPUT_WINDOW_SHARE: u64 = 4;
const LOCAL_CONTEXT_ENV: &str = "RAKAZO_LOCAL_CONTEXT_WINDOW";
const LOCAL_OUTPUT_ENV: &str = "RAKAZO_LOCAL_MAX_TOKENS";

#[derive(Debug, thiserror::Error)]
pub(super) enum HistoryBudgetError {
    #[error("local model token limits must be positive integers")]
    InvalidLocalLimit,
    #[error(transparent)]
    Selection(#[from] ContextSelectionError),
}

pub(super) fn initial_messages(
    request: &AgentRunRequest,
    tools: Value,
    env: &HashMap<String, String>,
) -> Result<(Vec<Value>, u32), HistoryBudgetError> {
    let explicit_window = request.model.context_window;
    let explicit_output = request.model.max_tokens;
    let local = request.model.provider == crate::pi_runtime::LOCAL_PROVIDER_ID;
    let window = match (explicit_window, local) {
        (Some(window), _) => window,
        (None, true) => limit(env, LOCAL_CONTEXT_ENV)?.unwrap_or(LOCAL_CONTEXT_WINDOW),
        (None, false) => UNKNOWN_CONTEXT_WINDOW,
    };
    let window = request
        .context_budget_tokens
        .map_or(window, |cap| window.min(cap));
    let output = match (explicit_output, local) {
        (Some(output), _) => u64::from(output),
        (None, true) => {
            limit(env, LOCAL_OUTPUT_ENV)?.unwrap_or(u64::from(DEFAULT_COMPLETION_TOKENS))
        }
        (None, false) => u64::from(DEFAULT_COMPLETION_TOKENS),
    };
    if window == 0 || output == 0 || window > i64::MAX as u64 {
        return Err(ContextSelectionError::InvalidBudget.into());
    }
    let reserve = output
        .min((window / INPUT_WINDOW_SHARE).max(1))
        .min(u64::from(u32::MAX));
    let mut budget = ContextBudget::new(window as i64, reserve as i64, &request.instructions);
    budget.tools = tools;
    let mut options = ContextSelectionOptions::new(
        budget,
        request
            .context_strategy
            .unwrap_or(AgentContextStrategy::Current),
    );
    options.leading_user_tokens = Some(crate::context::message_tokens(
        &ContextMessage::user(CONVERSATION_START),
        None,
    ));

    let mut first = request
        .history
        .iter()
        .filter_map(|row| {
            let (role, content) = match (row.role, row.speaker.as_deref()) {
                (HistoryRole::System, _) if !row.content.trim().is_empty() => {
                    ("user", format!("System note: {}", row.content))
                }
                (HistoryRole::System, _) => return None,
                (_, Some(speaker)) => ("user", format!("[{speaker}]: {}", row.content)),
                (HistoryRole::User, None) => ("user", row.content.clone()),
                (HistoryRole::Assistant, None) if !row.content.trim().is_empty() => {
                    ("assistant", row.content.clone())
                }
                (HistoryRole::Assistant, None) => return None,
            };
            Some(ContextMessage {
                rakazo_history: true,
                ..ContextMessage::new(role, Value::String(content))
            })
        })
        .collect::<Vec<_>>();
    let prompt = match &request.prompt_speaker {
        Some(speaker) => format!("[{speaker}]: {}", request.prompt),
        None => request.prompt.clone(),
    };
    first.push(ContextMessage::user(prompt));

    let picked = select_context(&first, &options)?;
    let mut messages = Vec::with_capacity(picked.messages.len() + 2);
    if !request.instructions.trim().is_empty() {
        messages.push(json!({"role": "system", "content": request.instructions}));
    }
    if picked
        .messages
        .first()
        .is_some_and(|row| row.role == "assistant")
    {
        messages.push(json!({"role": "user", "content": CONVERSATION_START}));
    }
    messages.extend(
        picked
            .messages
            .into_iter()
            .map(|row| json!({"role": row.role, "content": row.content})),
    );
    Ok((messages, reserve as u32))
}

fn limit(env: &HashMap<String, String>, key: &str) -> Result<Option<u64>, HistoryBudgetError> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or(HistoryBudgetError::InvalidLocalLimit)
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runtime::{AgentRunModel, HistoryMessage};

    fn row(role: HistoryRole, content: impl Into<String>) -> HistoryMessage {
        HistoryMessage {
            role,
            content: content.into(),
            id: None,
            created_at: None,
            speaker: None,
            segments: None,
            images: None,
            transcript: None,
        }
    }

    #[test]
    fn selection_keeps_the_current_prompt_under_the_model_window() {
        let mut request = AgentRunRequest {
            prompt: "What was the recent decision?".into(),
            instructions: "Answer from the conversation.".into(),
            history: vec![
                row(HistoryRole::User, "old text ".repeat(600)),
                row(HistoryRole::User, "Choose Friday"),
                row(HistoryRole::Assistant, "Friday it is"),
            ],
            model: AgentRunModel {
                context_window: Some(512),
                max_tokens: Some(256),
                ..Default::default()
            },
            ..Default::default()
        };
        let (wire, output) = initial_messages(&request, json!([]), &HashMap::new()).unwrap();
        assert_eq!(output, 128);
        assert_eq!(wire.len(), 4);
        assert_eq!(wire[1]["content"], "Choose Friday");
        assert_eq!(wire[3]["content"], request.prompt);

        request.prompt = "too much ".repeat(500);
        assert!(matches!(
            initial_messages(&request, json!([]), &HashMap::new()),
            Err(HistoryBudgetError::Selection(
                ContextSelectionError::Budget(_)
            ))
        ));
    }

    #[test]
    fn local_model_uses_its_operator_declared_window_and_output_limit() {
        let mut env = HashMap::from([
            (LOCAL_CONTEXT_ENV.to_owned(), "1024".into()),
            (LOCAL_OUTPUT_ENV.to_owned(), "123".into()),
        ]);
        let request = AgentRunRequest {
            model: AgentRunModel {
                provider: "local".into(),
                ..Default::default()
            },
            prompt: "Hello".into(),
            ..Default::default()
        };
        assert_eq!(initial_messages(&request, json!([]), &env).unwrap().1, 123);
        env.insert(LOCAL_CONTEXT_ENV.into(), "0".into());
        assert!(matches!(
            initial_messages(&request, json!([]), &env),
            Err(HistoryBudgetError::InvalidLocalLimit)
        ));
    }
}
