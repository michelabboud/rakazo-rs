//! Initial text transcript and budget for the OpenAI-compatible Pi runtime.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::agent_runtime::{AgentContextStrategy, AgentRunRequest, HistoryRole};
use crate::context::{
    CONVERSATION_START, ContextBudget, ContextMessage, ContextSelectionError,
    ContextSelectionOptions, select_context,
};

// Model defaults in contracts/src/models.rs and TS pi-runtime-limits.ts.
const DEFAULT_MODEL_CONTEXT_WINDOW: u64 = 262_144;
const DEFAULT_MODEL_MAX_TOKENS: u64 = 4_096;
const REASONING_MODEL_MAX_TOKENS: u64 = 32_768;
const LOCAL_CONTEXT_WINDOW: u64 = 32_768;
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

#[derive(Debug)]
pub(super) struct OutputLimits {
    pub(super) window: i64,
    pub(super) reserve: u32,
    pub(super) send: Option<u32>,
    pub(super) recovery_ceiling: u32,
}

pub(super) fn initial_messages(
    request: &AgentRunRequest,
    tools: Value,
    env: &HashMap<String, String>,
) -> Result<(Vec<Value>, OutputLimits), HistoryBudgetError> {
    let explicit_window = request.model.context_window;
    let explicit_output = request.model.max_tokens;
    let local = request.model.provider == crate::pi_runtime::LOCAL_PROVIDER_ID;
    let openrouter = matches!(request.model.provider.as_str(), "openrouter" | "scripted");
    let window = match (explicit_window, local) {
        (Some(window), _) => window,
        (None, true) => limit(env, LOCAL_CONTEXT_ENV)?.unwrap_or(LOCAL_CONTEXT_WINDOW),
        (None, false) => DEFAULT_MODEL_CONTEXT_WINDOW,
    };
    let window = request
        .context_budget_tokens
        .map_or(window, |cap| window.min(cap));
    let operator_output = if local && explicit_output.is_none() {
        limit(env, LOCAL_OUTPUT_ENV)?
    } else {
        None
    };
    let configured = explicit_output.map(u64::from).or(operator_output);
    // There is no model catalog yet, so an OpenRouter model of unknown kind gets the reasoning default.
    let reasoning = request.model.reasoning.unwrap_or(openrouter);
    let default = if !local && reasoning {
        REASONING_MODEL_MAX_TOKENS
    } else {
        DEFAULT_MODEL_MAX_TOKENS
    };
    let output = configured.unwrap_or(default);
    if window == 0 || output == 0 || window > i64::MAX as u64 {
        return Err(ContextSelectionError::InvalidBudget.into());
    }
    let window_share = (window / INPUT_WINDOW_SHARE).max(1).min(u64::from(u32::MAX));
    let reserve = output.min(window_share) as u32;
    let limits = OutputLimits {
        window: window as i64,
        reserve,
        send: (configured.is_some() || local || openrouter).then_some(reserve),
        recovery_ceiling: if configured.is_none() && openrouter {
            window_share as u32
        } else {
            reserve
        },
    };
    let mut budget = ContextBudget::new(limits.window, i64::from(limits.reserve), &request.instructions);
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
    Ok((messages, limits))
}

fn limit(env: &HashMap<String, String>, key: &str) -> Result<Option<u64>, HistoryBudgetError> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|value| (1..=i64::MAX as u64).contains(value))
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
        assert_eq!(output.reserve, 128);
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
    fn hosted_model_fits_long_input_and_two_hundred_turns() {
        let request = AgentRunRequest {
            prompt: "a".repeat(100_000),
            history: (0..200)
                .map(|_| row(HistoryRole::User, "An ordinary message"))
                .collect(),
            model: AgentRunModel {
                provider: "openai".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (wire, reserve) = initial_messages(&request, json!([]), &HashMap::new()).unwrap();
        assert_eq!(reserve.reserve, 4_096);
        assert_eq!(reserve.send, None);
        assert_eq!(wire.len(), 201);
        assert_eq!(wire.last().unwrap()["content"], request.prompt);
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
        assert_eq!(initial_messages(&request, json!([]), &env).unwrap().1.send, Some(123));
        env.insert(LOCAL_CONTEXT_ENV.into(), "0".into());
        assert!(matches!(
            initial_messages(&request, json!([]), &env),
            Err(HistoryBudgetError::InvalidLocalLimit)
        ));
    }
}
