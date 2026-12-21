//! Pure bot-mail send helpers (MSG-19): subject
//! derivation, threading references, outbound message
//! ids, the plus-tagged Reply-To and the sender header.
//! TS sources: `bot-mail-provider.ts` (send core) and
//! `bot-mail-threading.ts`.

use crate::secret_values::redact_secrets;

/// Most recipients one send carries (TS
/// `BOT_EMAIL_SEND_RECIPIENTS_MAX`).
pub const BOT_EMAIL_SEND_RECIPIENTS_MAX: usize = 10;
/// Longest send body in UTF-16 units (TS
/// `BOT_EMAIL_SEND_TEXT_MAX_CHARS`).
pub const BOT_EMAIL_SEND_TEXT_MAX_CHARS: usize = 20_000;
/// Longest subject in UTF-16 units (TS
/// `BOT_EMAIL_SUBJECT_MAX_CHARS`).
pub const BOT_EMAIL_SUBJECT_MAX_CHARS: usize = 500;
/// References kept on a reply (TS `MAX_REFERENCES`).
pub const MAX_REFERENCES: usize = 20;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn utf16_take(text: &str, units: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(units).collect();
    String::from_utf16_lossy(&units)
}

/// The subject of a send (TS send core): the given one
/// trimmed, else the original's with `Re: ` unless it
/// already starts `re:`; secrets removed when any are
/// held, line breaks as spaces, capped.
pub fn mail_subject(
    given: Option<&str>,
    original_subject: Option<&str>,
    secrets: &[String],
) -> String {
    let raw = match given.map(str::trim) {
        Some(subject) if !subject.is_empty() => subject.to_owned(),
        _ => match original_subject {
            Some(subject) if subject.to_lowercase().starts_with("re:") => subject.to_owned(),
            Some(subject) => format!("Re: {subject}"),
            None => String::new(),
        },
    };
    let redacted = if secrets.is_empty() {
        raw
    } else {
        redact_secrets(&raw, secrets)
    };
    let collapsed: String = redacted
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    utf16_take(&collapsed, BOT_EMAIL_SUBJECT_MAX_CHARS)
}

/// The `In-Reply-To` parent of a reply (TS send core):
/// the original's message id, else its last reference.
pub fn parent_message_id(message_id: Option<&str>, references: &[String]) -> Option<String> {
    message_id
        .map(str::to_owned)
        .or_else(|| references.last().cloned())
}

/// The references a reply carries (TS send core): the
/// original's plus its message id, the last 20; without
/// a message id, the original's references unchanged.
pub fn reply_references(message_id: Option<&str>, references: &[String]) -> Vec<String> {
    let mut joined: Vec<String> = references.to_vec();
    if let Some(message_id) = message_id {
        joined.push(message_id.to_owned());
    }
    let skip = joined.len().saturating_sub(MAX_REFERENCES);
    joined.into_iter().skip(skip).collect()
}

/// The thread a sent reply belongs to (TS
/// `effectiveThreadId`).
pub fn effective_thread_id(id: &str, thread_id: Option<&str>) -> String {
    thread_id.map(str::to_owned).unwrap_or_else(|| id.to_owned())
}

/// Outbound Message-ID for a row (TS
/// `makeOutboundMessageId`).
pub fn make_outbound_message_id(row_id: &str, domain: &str) -> String {
    format!("<{row_id}@{}>", domain.trim().to_lowercase())
}

fn safe_thread_tag(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && thread_id.len() <= 64
        && thread_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The plus-tagged Reply-To carrying the thread (TS
/// `makeReplyToAddress`): the tag only when the thread
/// id is a safe tag and the local part fits 64 octets.
pub fn make_reply_to_address(name: &str, thread_id: &str, domain: &str) -> String {
    let clean_domain = domain.trim().to_lowercase();
    let clean_name = name.trim().to_lowercase();
    if safe_thread_tag(thread_id) {
        let tagged = format!("{clean_name}+t.{thread_id}");
        if tagged.len() <= 64 {
            return format!("{tagged}@{clean_domain}");
        }
    }
    format!("{clean_name}@{clean_domain}")
}

/// The `From` header (TS send core): the bot name with
/// quotes, backslashes and line breaks removed, quoted.
pub fn sender_header(bot_name: &str, address: &str) -> String {
    let cleaned: String = bot_name
        .chars()
        .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n'))
        .collect();
    format!("\"{cleaned}\" <{address}>")
}

/// Whether a body length in UTF-16 units is sendable
/// (TS text bounds).
pub fn text_within_limits(text: &str) -> bool {
    !text.is_empty() && utf16_len(text) <= BOT_EMAIL_SEND_TEXT_MAX_CHARS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_derivation() {
        assert_eq!(mail_subject(Some("  Hi  "), None, &[]), "Hi");
        assert_eq!(
            mail_subject(None, Some("Launch"), &[]),
            "Re: Launch"
        );
        assert_eq!(
            mail_subject(None, Some("re: Launch"), &[]),
            "re: Launch"
        );
        assert_eq!(mail_subject(None, None, &[]), "");
        assert_eq!(
            mail_subject(Some("a\nb"), None, &[]),
            "a b"
        );
        let long = "x".repeat(600);
        assert_eq!(mail_subject(Some(&long), None, &[]).encode_utf16().count(), 500);
        // Secrets removed from the subject.
        assert_eq!(
            mail_subject(Some("code hunter2 here"), None, &["hunter2".to_owned()]),
            "code [redacted] here"
        );
    }

    #[test]
    fn references_and_parent() {
        assert_eq!(
            parent_message_id(Some("<a@x>"), &["<r@x>".to_owned()]),
            Some("<a@x>".to_owned())
        );
        assert_eq!(
            parent_message_id(None, &["<r@x>".to_owned()]),
            Some("<r@x>".to_owned())
        );
        assert_eq!(parent_message_id(None, &[]), None);
        let refs: Vec<String> = (0..25).map(|i| format!("<r{i}@x>")).collect();
        let out = reply_references(Some("<last@x>"), &refs);
        assert_eq!(out.len(), 20);
        assert_eq!(out[0], "<r6@x>");
        assert_eq!(out.last().unwrap(), "<last@x>");
        assert_eq!(reply_references(None, &refs).len(), 20);
    }

    #[test]
    fn ids_and_reply_to() {
        assert_eq!(
            make_outbound_message_id("msg_1", " Mail.Test "),
            "<msg_1@mail.test>"
        );
        assert_eq!(
            make_reply_to_address("MailBot", "thr-1_2", "Mail.Test"),
            "mailbot+t.thr-1_2@mail.test"
        );
        // Unsafe tag (contains a dot) falls back plain.
        assert_eq!(
            make_reply_to_address("MailBot", "thr.1", "Mail.Test"),
            "mailbot@mail.test"
        );
        // Long name + tag overflows 64 octets: plain.
        let long_name = "a".repeat(60);
        assert_eq!(
            make_reply_to_address(&long_name, "thr1", "x.test"),
            format!("{long_name}@x.test")
        );
        assert_eq!(
            sender_header("My \"Bot\"\nName", "b@x.test"),
            "\"My BotName\" <b@x.test>"
        );
    }
}
