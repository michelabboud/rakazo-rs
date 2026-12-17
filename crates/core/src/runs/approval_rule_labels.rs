//! Approval-rule suggestion labels (ACC-23): the card
//! title and the looseness order over rule effects.
//! TS source: `run-tools-approval-rules.ts`
//! (`cardTitle`, `LOOSENESS`, `currentEffect`). The label
//! itself is `crate::approval_rules::approval_rule_label`.

use rakazo_contracts::integrations::ActionApprovalEffect;

/// The change a suggestion asks for (TS `Change`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleChange {
    Allow,
    Ask,
    Block,
    Remove,
}

impl RuleChange {
    /// The effect the change saves; `remove` saves none.
    pub fn effect(self) -> Option<ActionApprovalEffect> {
        match self {
            RuleChange::Allow => Some(ActionApprovalEffect::AlwaysAllow),
            RuleChange::Ask => Some(ActionApprovalEffect::RequireApproval),
            RuleChange::Block => Some(ActionApprovalEffect::Deny),
            RuleChange::Remove => None,
        }
    }

    /// The change named by its wire value.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "allow" => Some(RuleChange::Allow),
            "ask" => Some(RuleChange::Ask),
            "block" => Some(RuleChange::Block),
            "remove" => Some(RuleChange::Remove),
            _ => None,
        }
    }

    /// The wire value.
    pub fn wire(self) -> &'static str {
        match self {
            RuleChange::Allow => "allow",
            RuleChange::Ask => "ask",
            RuleChange::Block => "block",
            RuleChange::Remove => "remove",
        }
    }
}

/// Looseness order from strictest to loosest; no rule
/// sits between asking and allowing (TS `LOOSENESS`).
pub fn looseness(effect: Option<ActionApprovalEffect>) -> u8 {
    match effect {
        Some(ActionApprovalEffect::Deny) => 0,
        Some(ActionApprovalEffect::RequireApproval) => 1,
        None => 2,
        Some(ActionApprovalEffect::AlwaysAllow) => 3,
    }
}

/// The strictest shown rule decides, as at the gate;
/// no rule means the approval mode decides.
pub fn current_effect<'a>(
    effects: impl IntoIterator<Item = &'a ActionApprovalEffect>,
) -> Option<ActionApprovalEffect> {
    effects
        .into_iter()
        .min_by_key(|effect| looseness(Some(**effect)))
        .copied()
}

/// Whether `candidate` loosens `current` (ACC-23 R11).
pub fn looser_than(
    candidate: Option<ActionApprovalEffect>,
    current: Option<ActionApprovalEffect>,
) -> bool {
    looseness(candidate) > looseness(current)
}

/// The characters `CARD_TITLE_ESCAPED_CHARACTERS` names:
/// backslash, backtick, asterisk, underscore, brackets,
/// angle brackets, tilde, and pipe.
const CARD_TITLE_ESCAPED: &[char] = &['\\', '`', '*', '_', '[', ']', '<', '>', '~', '|'];

/// Backslash-escape the label's special characters,
/// once, for a card title in Markdown (ACC-23 K1).
pub fn escape_card_title(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if CARD_TITLE_ESCAPED.contains(&ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// `Always allow “<label>”?` and its siblings (K1).
pub fn card_title(change: RuleChange, label: &str) -> String {
    let name = format!("\u{201C}{}\u{201D}", escape_card_title(label));
    match change {
        RuleChange::Allow => format!("Always allow {name}?"),
        RuleChange::Ask => format!("Always ask before {name}?"),
        RuleChange::Block => format!("Block {name}?"),
        RuleChange::Remove => format!("Remove your rule for {name}?"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_escape_once() {
        assert_eq!(
            card_title(RuleChange::Allow, "web_fetch"),
            "Always allow \u{201C}web\\_fetch\u{201D}?"
        );
        assert_eq!(
            card_title(RuleChange::Remove, "a*b[c]"),
            "Remove your rule for \u{201C}a\\*b\\[c\\]\u{201D}?"
        );
        assert_eq!(card_title(RuleChange::Ask, "x"), "Always ask before \u{201C}x\u{201D}?");
        assert_eq!(card_title(RuleChange::Block, "x"), "Block \u{201C}x\u{201D}?");
    }

    #[test]
    fn strictest_rule_is_current() {
        use ActionApprovalEffect::*;
        assert_eq!(current_effect([AlwaysAllow, Deny, RequireApproval].iter()), Some(Deny));
        assert_eq!(current_effect([AlwaysAllow].iter()), Some(AlwaysAllow));
        assert_eq!(current_effect(std::iter::empty()), None);
    }

    #[test]
    fn looseness_order() {
        use ActionApprovalEffect::*;
        assert!(looser_than(Some(AlwaysAllow), Some(Deny)));
        assert!(looser_than(None, Some(RequireApproval)));
        assert!(looser_than(Some(AlwaysAllow), None));
        assert!(looser_than(Some(RequireApproval), Some(Deny)));
        assert!(!looser_than(Some(Deny), Some(RequireApproval)));
        assert!(!looser_than(None, None));
        assert_eq!(RuleChange::from_wire("block"), Some(RuleChange::Block));
        assert_eq!(RuleChange::Block.wire(), "block");
        assert_eq!(RuleChange::Remove.effect(), None);
    }
}
