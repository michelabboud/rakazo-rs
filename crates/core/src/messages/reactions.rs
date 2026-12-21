//! TS sources: `packages/core/src/messages/message-reactions.ts`
//! (`messageReaction`) and `message-replies.ts`
//! (`memberMessageAlerts`, MSG-22).

use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_contracts::threads_rpc::MESSAGE_REACTIONS;

/// The `text` a block carries, when its kind has one (TS
/// `"text" in block && typeof block.text === "string"`).
pub fn block_text(block: &MessageBlock) -> Option<&str> {
    match block {
        MessageBlock::Text { text, .. }
        | MessageBlock::Ask { text, .. }
        | MessageBlock::Computer { text, .. }
        | MessageBlock::Meta { text, .. }
        | MessageBlock::Progress { text, .. }
        | MessageBlock::Handoff { text, .. }
        | MessageBlock::ChannelMessage { text, .. }
        | MessageBlock::BotMessageSent { text, .. }
        | MessageBlock::BotMessageReceived { text, .. } => Some(text),
        _ => None,
    }
}

/// TS `messageReaction`: an emoji-only user reply is a reaction.
///
/// `has_reply_quotes` mirrors TS `replyQuotes`: a reply with
/// quotes is a message even when its saved text is one emoji.
pub fn message_reaction<'a>(
    is_user: bool,
    blocks: &'a [MessageBlock],
    reply_to_message_id: Option<&str>,
    has_reply_quotes: bool,
) -> Option<&'a str> {
    if !is_user || reply_to_message_id.is_none() || blocks.len() != 1 || has_reply_quotes {
        return None;
    }
    let MessageBlock::Text { text, .. } = &blocks[0] else {
        return None;
    };
    MESSAGE_REACTIONS
        .iter()
        .find(|reaction| **reaction == text.as_str())
        .copied()
}

/// TS `memberMessageAlerts`: whether a person's message alerts
/// the rest of the space, by push or on the desktop. Typed text
/// does; a spoken call turn, a reaction, or a file sent alone
/// does not.
pub fn member_message_alerts(
    call_id: Option<&str>,
    blocks: &[MessageBlock],
    reply_to_message_id: Option<&str>,
) -> bool {
    call_id.is_none()
        && message_reaction(true, blocks, reply_to_message_id, false).is_none()
        && blocks
            .iter()
            .filter_map(block_text)
            .any(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_block(text: &str) -> MessageBlock {
        MessageBlock::Text {
            text: text.to_owned(),
            peer_inline: None,
        }
    }

    #[test]
    fn plain_text_alerts() {
        assert!(member_message_alerts(None, &[text_block("hello")], None));
        assert!(member_message_alerts(
            None,
            &[text_block("hello")],
            Some("m1")
        ));
    }

    #[test]
    fn call_turns_reactions_and_blank_text_do_not_alert() {
        assert!(!member_message_alerts(
            Some("call1"),
            &[text_block("hello")],
            None
        ));
        assert!(!member_message_alerts(
            None,
            &[text_block("👍")],
            Some("m1")
        ));
        assert!(!member_message_alerts(None, &[text_block("   ")], None));
        assert!(!member_message_alerts(None, &[], None));
    }

    #[test]
    fn emoji_without_a_parent_is_a_message() {
        assert!(member_message_alerts(None, &[text_block("👍")], None));
    }

    #[test]
    fn reaction_needs_one_emoji_text_block() {
        assert_eq!(
            message_reaction(true, &[text_block("❤️")], Some("m1"), false),
            Some("❤️")
        );
        assert_eq!(
            message_reaction(true, &[text_block("❤️")], Some("m1"), true),
            None
        );
        assert_eq!(
            message_reaction(false, &[text_block("❤️")], Some("m1"), false),
            None
        );
        assert_eq!(
            message_reaction(
                true,
                &[text_block("❤️"), text_block("more")],
                Some("m1"),
                false
            ),
            None
        );
        assert_eq!(
            message_reaction(true, &[text_block("nice")], Some("m1"), false),
            None
        );
    }
}
