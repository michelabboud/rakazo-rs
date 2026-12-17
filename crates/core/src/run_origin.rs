//! Run origin resolution (TOOL-39 step A, T39-2):
//! TS `loadRunOrigin` in
//! `packages/adapters/src/runs/lifecycle/run-origin.ts`,
//! pure over the rows the db loader fetched. A
//! delegated run (helper/helper_result) follows its
//! delegating run through at most two steps; an origin
//! that cannot be proved refuses the run.

use serde_json::Value;

/// TS `RUN_ORIGIN_UNAUTHORIZED_ERROR` (core run-error).
pub const RUN_ORIGIN_UNAUTHORIZED_ERROR: &str =
    "The originating conversation no longer authorizes this task.";

/// TS `isDelegatedRun`.
pub fn is_delegated_run(trigger: &str) -> bool {
    trigger == crate::runs::run_state::BACKGROUND_HELPER_TRIGGER
        || trigger == crate::runs::run_state::HELPER_RESULT_TRIGGER
}

/// One candidate origin run the loader fetched (or
/// its absence, when the chain row does not match the
/// run's bot, space, and user).
#[derive(Clone, Debug, Default)]
pub struct OriginStep {
    pub present: bool,
    pub id: String,
    pub trigger: String,
    pub cancelled: bool,
    /// A bot reply on this run carries a typed answer
    /// to an ask card (TS `isTypedAnswerBlock`).
    pub has_typed_answer: bool,
    /// The origin's thread group is gone, archived,
    /// or no longer contains this bot.
    pub group_invalid: bool,
    pub has_source_message: bool,
    /// The source message was written by a person.
    pub source_is_user: bool,
    /// A bot reply carries an answered question card
    /// (TS `isAnsweredQuestionBlock`).
    pub has_answered_question: bool,
}

/// The resolution outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginDecision {
    /// No delegation to resolve.
    None,
    /// The origin is `steps[index]`.
    Origin(usize),
    /// Delegation was claimed but cannot be proved.
    Refused,
}

/// TS `loadRunOrigin` walk over fetched steps.
pub fn resolve_origin(
    trigger: &str,
    delegated_from: Option<&str>,
    steps: &[OriginStep],
) -> OriginDecision {
    if !is_delegated_run(trigger) || delegated_from.is_none() {
        return OriginDecision::None;
    }
    for (depth, step) in steps.iter().take(2).enumerate() {
        if !step.present {
            return OriginDecision::Refused;
        }
        if step.cancelled && !step.has_typed_answer {
            return OriginDecision::Refused;
        }
        if step.group_invalid {
            return OriginDecision::Refused;
        }
        if !is_delegated_run(&step.trigger) {
            if !step.has_source_message {
                if step.trigger == "user" && step.has_answered_question {
                    return OriginDecision::Origin(depth);
                }
                if matches!(step.trigger.as_str(), "user" | "follow_up" | "messaging") {
                    return OriginDecision::Refused;
                }
            }
            return OriginDecision::Origin(depth);
        }
    }
    OriginDecision::Refused
}

fn text_field<'a>(block: &'a Value, key: &str) -> Option<&'a str> {
    block.get(key).and_then(Value::as_str)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
    }
}

/// TS `isTypedAnswerBlock` over a stored (opened) block.
pub fn is_typed_answer_block(block: &Value) -> bool {
    text_field(block, "kind") == Some("ask")
        && text_field(block, "status") == Some("answered")
        && truthy(block.get("answerMessageId"))
}

/// TS `isQuestionAskBlock` (core asks/ask-kind).
pub fn is_question_ask_block(block: &Value) -> bool {
    text_field(block, "kind") == Some("ask")
        && !is_secret_ask_block(block)
        && !truthy(block.get("approvalEffectId"))
        && !truthy(block.get("instructionUpdate"))
}

fn is_secret_ask_block(block: &Value) -> bool {
    text_field(block, "kind") == Some("ask")
        && text_field(block, "input") == Some("secret")
        && !truthy(block.get("approvalEffectId"))
}

/// TS `isAnsweredQuestionBlock` over a stored block.
pub fn is_answered_question_block(block: &Value) -> bool {
    text_field(block, "kind") == Some("ask")
        && is_question_ask_block(block)
        && !truthy(block.get("settingsUpdate"))
        && text_field(block, "status") == Some("answered")
        && !truthy(block.get("dismissed"))
        && !truthy(block.get("expired"))
        && text_field(block, "answer").is_some_and(|answer| !answer.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(trigger: &str) -> OriginStep {
        OriginStep {
            present: true,
            id: "origin1".to_owned(),
            trigger: trigger.to_owned(),
            has_source_message: true,
            ..OriginStep::default()
        }
    }

    #[test]
    fn non_delegated_has_no_origin() {
        assert_eq!(
            resolve_origin("user", Some("x"), &[step("user")]),
            OriginDecision::None
        );
        assert_eq!(
            resolve_origin("helper", None, &[]),
            OriginDecision::None
        );
    }

    #[test]
    fn direct_origin_resolves() {
        assert_eq!(
            resolve_origin("helper_result", Some("o1"), &[step("user")]),
            OriginDecision::Origin(0)
        );
    }

    #[test]
    fn two_step_chain_resolves_at_depth_one() {
        let mut second = step("user");
        second.id = "origin2".to_owned();
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[step("helper"), second]),
            OriginDecision::Origin(1)
        );
    }

    #[test]
    fn three_steps_refused() {
        let steps = [step("helper"), step("helper"), step("user")];
        assert_eq!(
            resolve_origin("helper", Some("o1"), &steps),
            OriginDecision::Refused
        );
    }

    #[test]
    fn absent_or_invalid_refused() {
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[OriginStep::default()]),
            OriginDecision::Refused
        );
        let mut cancelled = step("user");
        cancelled.cancelled = true;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[cancelled]),
            OriginDecision::Refused
        );
        let mut group = step("user");
        group.group_invalid = true;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[group]),
            OriginDecision::Refused
        );
    }

    #[test]
    fn cancelled_with_typed_answer_survives() {
        let mut cancelled = step("user");
        cancelled.cancelled = true;
        cancelled.has_typed_answer = true;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[cancelled]),
            OriginDecision::Origin(0)
        );
    }

    #[test]
    fn missing_source_rules() {
        let mut user_no_source = step("user");
        user_no_source.has_source_message = false;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[user_no_source.clone()]),
            OriginDecision::Refused
        );
        user_no_source.has_answered_question = true;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[user_no_source]),
            OriginDecision::Origin(0)
        );
        let mut routine_no_source = step("routine");
        routine_no_source.has_source_message = false;
        assert_eq!(
            resolve_origin("helper", Some("o1"), &[routine_no_source]),
            OriginDecision::Origin(0)
        );
    }

    #[test]
    fn block_predicates() {
        let typed = json!({"kind": "ask", "status": "answered", "answerMessageId": "m1"});
        assert!(is_typed_answer_block(&typed));
        let pending = json!({"kind": "ask", "status": "pending", "answerMessageId": "m1"});
        assert!(!is_typed_answer_block(&pending));
        let answered = json!({"kind": "ask", "status": "answered", "answer": " B "});
        assert!(is_answered_question_block(&answered));
        let approval = json!({"kind": "ask", "status": "answered", "answer": "allow", "approvalEffectId": "e1"});
        assert!(!is_answered_question_block(&approval));
        let blank = json!({"kind": "ask", "status": "answered", "answer": "  "});
        assert!(!is_answered_question_block(&blank));
    }
}
