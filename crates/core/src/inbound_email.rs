//! Inbound email value types and pure rules (MSG-20):
//! the reader's output shape (TS `InboundEmail`), the
//! recipient-name and sender rules, the thread-tag
//! reading and best-match pick, and the domain/secret
//! settings check. Raw parsing and DKIM are MSG-29
//! behind the `InboundEmailReader` trait.

/// Largest raw message accepted (TS
/// `INBOUND_EMAIL_MAX_BYTES`).
pub const INBOUND_EMAIL_MAX_BYTES: usize = 25 * 1024 * 1024;
/// Messages one bot saves per day that start nothing
/// (TS `INBOX_DAILY_LIMIT`).
pub const INBOX_DAILY_LIMIT: i64 = 500;
/// Longest subject or sender name kept (TS
/// `HEADER_MAX_CHARS`).
pub const HEADER_MAX_CHARS: usize = 500;
/// To/Cc entries stored per message (TS
/// `LIST_STORED_MAX`).
pub const LIST_STORED_MAX: usize = 100;
/// References kept per message.
pub const MAX_REFERENCES: usize = 20;

/// One file carried by an inbound mail (TS
/// `InboundEmail["attachments"]` entry).
#[derive(Clone, Debug, Default)]
pub struct InboundEmailAttachment {
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub inline: bool,
}

/// A parsed inbound mail (TS `InboundEmail`).
#[derive(Clone, Debug, Default)]
pub struct InboundEmail {
    pub key: String,
    pub from: Option<InboundSender>,
    pub message_id: Option<String>,
    pub references: Vec<String>,
    pub authenticated: bool,
    pub sender_authenticated: bool,
    pub unauthenticated_reason: Option<String>,
    pub temporary_failure: bool,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub date: Option<String>,
    pub text: String,
    pub previous_text: Option<String>,
    pub whole_text: String,
    pub model_text: String,
    pub automated: bool,
    pub auto_generated: bool,
    pub attachments: Vec<InboundEmailAttachment>,
}

/// The single From mailbox (TS `from`).
#[derive(Clone, Debug, Default)]
pub struct InboundSender {
    pub address: String,
    pub name: String,
}

/// The domain part of an address (after the last `@`).
pub fn domain_of(address: &str) -> &str {
    match address.rfind('@') {
        Some(at) => &address[at + 1..],
        None => address,
    }
}

/// The bot name an address on this domain reaches: before
/// `@`, lower case, up to the first `+` or space (TS
/// `recipientName`; N4).
pub fn recipient_name(address: &str, domain: &str) -> Option<String> {
    let at = address.rfind('@')?;
    if at == 0 {
        return None;
    }
    if address[at + 1..].trim().to_lowercase() != domain {
        return None;
    }
    let local = address[..at].trim().to_lowercase();
    let name = local.split(['+', ' ']).next().unwrap_or_default();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Why nothing may start, first match (TS `ineligible`;
/// N8): automated, unauthenticated, from this server's
/// domain, or not addressed to this bot.
pub fn ineligible_reason(
    email: &InboundEmail,
    sender: &str,
    domain: &str,
    addressed: bool,
) -> Option<&'static str> {
    if email.automated {
        Some("automated")
    } else if !email.sender_authenticated {
        Some("unauthenticated")
    } else if domain_of(sender) == domain {
        Some("from a bot")
    } else if !addressed {
        Some("not addressed to this bot")
    } else {
        None
    }
}

/// The stricter owner-words bar (TS `notOwnerWords`; N12):
/// the ineligibility reason, else automated (auto-generated)
/// or unauthenticated.
pub fn not_owner_words_reason(
    email: &InboundEmail,
    sender: &str,
    domain: &str,
    addressed: bool,
) -> Option<&'static str> {
    if let Some(reason) = ineligible_reason(email, sender, domain, addressed) {
        return Some(reason);
    }
    if email.auto_generated {
        Some("automated")
    } else if !email.authenticated {
        Some("unauthenticated")
    } else {
        None
    }
}

/// Which senders may start this bot's routines (TS
/// `allowed`; N9): the owner's own address allows `owner`
/// and `domain`, their domain allows `domain`, else none —
/// and nothing when mail is ineligible or the account has
/// no address.
pub fn allowed_senders(
    ineligible: Option<&str>,
    owner_email: Option<&str>,
    sender: &str,
) -> Vec<&'static str> {
    let Some(owner_email) = owner_email else {
        return Vec::new();
    };
    if ineligible.is_some() {
        return Vec::new();
    }
    if sender == owner_email {
        vec!["owner", "domain"]
    } else if domain_of(sender) == domain_of(owner_email) {
        vec!["domain"]
    } else {
        Vec::new()
    }
}

/// The thread id a plus-tagged address carries (TS
/// `extractThreadTagFromAddress`): `name+t.<id>@domain`
/// with the id in `[A-Za-z0-9_-]{1,64}`.
pub fn extract_thread_tag(address: &str, domain: &str) -> Option<String> {
    let at = address.rfind('@')?;
    if at == 0 {
        return None;
    }
    if address[at + 1..].trim().to_lowercase() != domain.trim().to_lowercase() {
        return None;
    }
    let local = address[..at].trim();
    let separator = local.find(['+', ' '])?;
    let tag = &local[separator + 1..];
    let thread_id = tag.strip_prefix("t.")?;
    if thread_id.is_empty()
        || thread_id.len() > 64
        || !thread_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(thread_id.to_owned())
}

/// One existing row a thread resolution matched (TS
/// `ThreadMatchCandidate`).
#[derive(Clone, Debug)]
pub struct ThreadMatchCandidate {
    pub id: String,
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
    /// The receipt time as the database renders it
    /// (`YYYY-MM-DD HH:MM:SS[.ffffff]`), which orders
    /// lexicographically.
    pub received_at: String,
}

fn effective_thread(candidate: &ThreadMatchCandidate) -> &str {
    candidate.thread_id.as_deref().unwrap_or(&candidate.id)
}

/// The best-matching existing thread (TS
/// `pickBestMatchingThread`): the newest matching
/// reference in list order (last first), else the
/// earliest matching row.
pub fn pick_best_matching_thread(
    matches: &[ThreadMatchCandidate],
    references: &[String],
) -> Option<String> {
    if matches.is_empty() {
        return None;
    }
    let mut by_message_id: std::collections::HashMap<&str, &ThreadMatchCandidate> =
        std::collections::HashMap::new();
    for row in matches {
        let Some(message_id) = row.message_id.as_deref() else {
            continue;
        };
        let existing = by_message_id.get(message_id).copied();
        if existing.is_none_or(|e| row.received_at < e.received_at) {
            by_message_id.insert(message_id, row);
        }
    }
    for reference in references.iter().rev() {
        if let Some(matched) = by_message_id.get(reference.as_str()) {
            return Some(effective_thread(matched).to_owned());
        }
    }
    let earliest = matches
        .iter()
        .min_by(|a, b| a.received_at.cmp(&b.received_at))
        .expect("non-empty");
    Some(effective_thread(earliest).to_owned())
}

/// The domain/secret settings check (TS
/// `inboundEmailFromEnv`; N1): both or neither, a domain
/// shaped like `bots.example.com`, a secret of at least
/// 32 characters. The texts are TS's start-failure texts.
pub fn inbound_email_settings(
    domain: Option<&str>,
    secret: Option<&str>,
) -> Result<Option<(String, String)>, String> {
    let domain = domain.map(str::trim).filter(|v| !v.is_empty());
    let secret = secret.filter(|v| !v.is_empty());
    match (domain, secret) {
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => {
            Err("Set INBOUND_EMAIL_DOMAIN and INBOUND_EMAIL_SECRET together".to_owned())
        }
        (Some(domain), Some(secret)) => {
            let domain = domain.to_lowercase();
            if !is_domain_name(&domain) {
                return Err(
                    "INBOUND_EMAIL_DOMAIN must be a domain name such as bots.example.com"
                        .to_owned(),
                );
            }
            if secret.chars().count() < 32 {
                return Err("INBOUND_EMAIL_SECRET must be at least 32 characters".to_owned());
            }
            Ok(Some((domain, secret.to_owned())))
        }
    }
}

/// The TS domain pattern without regex: labels of 1..63
/// letters/digits/hyphens (not led or trailed by a
/// hyphen), at least two labels, the last all letters
/// (2..63) or a punycode `xn--` label; total at most 253.
fn is_domain_name(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for (index, label) in labels.iter().enumerate() {
        let last = index + 1 == labels.len();
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if last && label.starts_with("xn--") {
            if label.len() < 6
                || !label[4..]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return false;
            }
            continue;
        }
        let ok = if last {
            label.len() >= 2 && label.bytes().all(|b| b.is_ascii_lowercase())
        } else {
            label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if !ok {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipient_names_match_ts() {
        assert_eq!(
            recipient_name("Bot+t.thread-1@Mail.Test", "mail.test").as_deref(),
            Some("bot")
        );
        assert_eq!(recipient_name("bot@other.test", "mail.test"), None);
        assert_eq!(recipient_name("@mail.test", "mail.test"), None);
        assert_eq!(
            recipient_name("bot name@mail.test", "mail.test").as_deref(),
            Some("bot")
        );
    }

    #[test]
    fn tags_match_ts() {
        assert_eq!(
            extract_thread_tag("bot+t.thread_1-x@mail.test", "mail.test").as_deref(),
            Some("thread_1-x")
        );
        assert_eq!(extract_thread_tag("bot@mail.test", "mail.test"), None);
        assert_eq!(extract_thread_tag("bot+t.@mail.test", "mail.test"), None);
    }

    #[test]
    fn pick_prefers_late_reference_then_earliest() {
        let at = |s: &str| s.to_owned();
        let rows = vec![
            ThreadMatchCandidate {
                id: "r1".into(),
                thread_id: Some("t1".into()),
                message_id: Some("<a@x>".into()),
                received_at: at("2026-01-02 00:00:00"),
            },
            ThreadMatchCandidate {
                id: "r2".into(),
                thread_id: None,
                message_id: Some("<b@x>".into()),
                received_at: at("2026-01-01 00:00:00"),
            },
        ];
        assert_eq!(
            pick_best_matching_thread(&rows, &["<a@x>".into()]).as_deref(),
            Some("t1")
        );
        assert_eq!(
            pick_best_matching_thread(&rows, &["<zzz@x>".into()]).as_deref(),
            Some("r2")
        );
    }

    #[test]
    fn settings_texts_match_ts() {
        assert_eq!(inbound_email_settings(None, None).unwrap(), None);
        assert_eq!(
            inbound_email_settings(Some("mail.test"), None).unwrap_err(),
            "Set INBOUND_EMAIL_DOMAIN and INBOUND_EMAIL_SECRET together"
        );
        assert_eq!(
            inbound_email_settings(Some("nodot"), Some(&"s".repeat(32))).unwrap_err(),
            "INBOUND_EMAIL_DOMAIN must be a domain name such as bots.example.com"
        );
        assert_eq!(
            inbound_email_settings(Some("bots.example.com"), Some("short")).unwrap_err(),
            "INBOUND_EMAIL_SECRET must be at least 32 characters"
        );
        assert!(
            inbound_email_settings(Some("bots.example.com"), Some(&"s".repeat(32)))
                .unwrap()
                .is_some()
        );
    }
}
