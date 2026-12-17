//! Start-of-run decisions after assembly (TOOL-39
//! step C): the space model lock against a saved
//! turn's pinned model (T39-21). Dispatch order
//! stays T39-1 as assembled in `run_context` and
//! `dispatch`: claim, load (origin, records, facts,
//! `run.started`), tools selected, saved turn wired,
//! then this check, then the model.
//!
//! Seams: a routine failing before the model also
//! takes the routine back-off or pause (T39-22,
//! MEM-32, not yet ported); open tool questions from
//! an earlier attempt expire at `run.started`
//! (T39-19, TOOL-37, not yet ported).

/// The fail-before-model message when a saved turn
/// is pinned to a model other than the space's
/// locked model; `None` to start the turn. TS
/// `lockedTurnError` from `ModelLockedError`.
pub fn locked_turn_error(
    model_lock: Option<&(String, String)>,
    checkpoint: Option<&str>,
) -> Option<String> {
    let (provider, id) = model_lock?;
    let pinned = serde_json::from_str::<serde_json::Value>(checkpoint?).ok()?;
    let pinned_provider = pinned.get("provider")?.as_str()?;
    let pinned_id = pinned.get("model")?.as_str()?;
    if pinned_provider == provider && pinned_id == id {
        return None;
    }
    Some(rakazo_db::space_policy::SpacePolicyError::ModelLocked.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock() -> (String, String) {
        ("openai".to_owned(), "gpt-x".to_owned())
    }

    #[test]
    fn no_lock_never_fails() {
        assert!(locked_turn_error(None, Some("{}")).is_none());
        let blob = r#"{"provider":"anthropic","model":"claude-y"}"#;
        assert!(locked_turn_error(None, Some(blob)).is_none());
    }

    #[test]
    fn matching_pin_starts() {
        let blob = r#"{"provider":"openai","model":"gpt-x","messages":[]}"#;
        assert!(locked_turn_error(Some(&lock()), Some(blob)).is_none());
    }

    #[test]
    fn differing_pin_fails_with_the_lock_text() {
        let blob = r#"{"provider":"anthropic","model":"claude-y"}"#;
        assert_eq!(
            locked_turn_error(Some(&lock()), Some(blob)).as_deref(),
            Some("This Space's owner chose the model for every bot")
        );
        let other_id = r#"{"provider":"openai","model":"gpt-other"}"#;
        assert!(locked_turn_error(Some(&lock()), Some(other_id)).is_some());
    }

    #[test]
    fn no_or_unreadable_checkpoint_starts() {
        assert!(locked_turn_error(Some(&lock()), None).is_none());
        assert!(locked_turn_error(Some(&lock()), Some("not json")).is_none());
        assert!(locked_turn_error(Some(&lock()), Some("{}")).is_none());
    }
}
