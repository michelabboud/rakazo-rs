//! Owner text commands parsed in a direct conversation
//! (ORG-34 W1): the stop word in each app language.
//! Everything that is not an exact command is a normal
//! message to the bot. TS source:
//! `parseMessagingCommand` in
//! `packages/core/src/messaging/messaging-commands.ts`.

/// The note a stopped-by-message stop leaves in the chat
/// (TS `STOPPED_BY_MESSAGE_NOTE`).
pub const STOPPED_NOTE: &str = "Stopped. Anything already done stays done.";

/// One owner text command (TS `MessagingCommand`): exact
/// `YES`/`NO`/`LEAVE` after trim and upper-case, or a stop
/// word under `is_stop_word`'s normalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessagingCommand {
    Approve,
    Decline,
    Leave,
    Stop,
}

/// Parse one direct-message text as an owner command (TS
/// `parseMessagingCommand`).
pub fn parse_messaging_command(text: &str) -> Option<MessagingCommand> {
    let normalized = text.trim().to_uppercase();
    match normalized.as_str() {
        "YES" => Some(MessagingCommand::Approve),
        "NO" => Some(MessagingCommand::Decline),
        "LEAVE" => Some(MessagingCommand::Leave),
        _ if is_stop_word(text) => Some(MessagingCommand::Stop),
        _ => None,
    }
}

/// "Stop" in each app language, so people can stop work
/// in their own words.
const STOP_WORDS: &[&str] = &[
    "STOP",
    "STOP NOW",
    // German
    "STOPP",
    "STOPP JETZT",
    // Spanish ("para" alone is too often just "for")
    "DETENTE",
    // Dutch
    "STOP NU",
    // Polish
    "ZATRZYMAJ",
    "PRZESTAŃ",
    // Russian
    "СТОП",
    "ОСТАНОВИСЬ",
    // Japanese
    "停止",
    "ストップ",
    "止めて",
    // Chinese
    "停下",
    // French
    "ARRÊTE",
    // Portuguese
    "PARE",
    // Korean
    "멈춰",
    "중지",
    // Turkish
    "DUR",
    // Hindi
    "रुको",
    // Hebrew
    "עצור",
    "תפסיק",
    // Thai
    "หยุด",
];

/// Whether the whole text is one of the stop commands:
/// trimmed, uppercased, whitespace collapsed, the
/// opening inverted marks and the trailing punctuation
/// run removed — then an exact set match, so "please
/// stop" is a normal message.
pub fn is_stop_word(text: &str) -> bool {
    let collapsed: Vec<&str> = text.split_whitespace().collect();
    let normalized = collapsed.join(" ").to_uppercase();
    let bare = normalized
        .trim_start_matches(['¡', '¿'])
        .trim_end_matches(['.', '!', '?', '…', '。', '！', '？', '।'])
        .trim();
    STOP_WORDS.contains(&bare)
}
