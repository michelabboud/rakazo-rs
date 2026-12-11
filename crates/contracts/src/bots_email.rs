//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-email.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! Note: TS `z.email()` and NFKD folding have no std equivalent; see unresolved gaps.

use serde::{Deserialize, Serialize};

pub const BOT_EMAIL_NAME_TAKEN: &str = "That address isn't available";

const RESERVED_BOT_EMAIL_NAMES: &[&str] = &[
    "abuse",
    "accounts",
    "admin",
    "administrator",
    "billing",
    "careers",
    "contact",
    "elie",
    "help",
    "hello",
    "hi",
    "hostmaster",
    "info",
    "jobs",
    "legal",
    "mail",
    "mailer-daemon",
    "marketing",
    "no-reply",
    "noc",
    "noreply",
    "notifications",
    "partners",
    "postmaster",
    "press",
    "privacy",
    "rakazo",
    "root",
    "sales",
    "security",
    "support",
    "team",
    "verify",
    "webmaster",
];

/// TS `isReservedBotEmailName`: reserved alone or before `.`/`-`/`_`, or anything `rakazo*`.
pub fn is_reserved_bot_email_name(name: &str) -> bool {
    if name.starts_with("rakazo") {
        return true;
    }
    RESERVED_BOT_EMAIL_NAMES.iter().any(|reserved| {
        name.starts_with(reserved)
            && matches!(
                name[reserved.len()..].chars().next(),
                None | Some('.' | '-' | '_')
            )
    })
}

/// Why a bot email name can't be claimed (TS `BotEmailNameProblem`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotEmailNameProblem {
    Length,
    Taken,
    Characters,
}

fn email_name_chars_ok(name: &str) -> bool {
    let mut chars = name.chars();
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    match chars.next() {
        Some(first) if valid(first) => {}
        _ => return false,
    }
    let body: String = chars.collect();
    let last_ok = body.chars().last().map(valid).unwrap_or(true);
    body.chars()
        .all(|c| valid(c) || matches!(c, '.' | '-' | '_'))
        && last_ok
        && !name.contains("..")
}

/// TS `BotEmailNameSchema` parse (trim, lowercase, 2..64, pattern, no `..`, not reserved).
pub fn parse_bot_email_name(raw: &str) -> Result<String, BotEmailNameProblem> {
    let name = raw.trim().to_lowercase();
    if name.chars().count() < 2 || name.chars().count() > 64 {
        return Err(BotEmailNameProblem::Length);
    }
    if !email_name_chars_ok(&name) {
        return Err(BotEmailNameProblem::Characters);
    }
    if is_reserved_bot_email_name(&name) {
        return Err(BotEmailNameProblem::Taken);
    }
    Ok(name)
}

/// TS `BotEmailRecipientSchema` transform: preserve mailbox casing, lowercase the domain.
/// Returns None when the address has no usable `@` split (approx. of `z.email()`).
pub fn normalize_bot_email_recipient(address: &str) -> Option<String> {
    let at = address.rfind('@')?;
    let (local, domain) = (&address[..at], &address[at + 1..]);
    if local.is_empty()
        || domain.is_empty()
        || address.chars().any(|c| c.is_whitespace())
        || !domain.contains('.') && domain != "localhost"
    {
        return None;
    }
    Some(format!("{local}@{}", domain.to_lowercase()))
}

/// TS `suggestedEmailName`: ASCII slug of the bot name, empty when not claimable.
/// TS folds accents via NFKD first; std-only port drops non-ASCII letters to separators.
pub fn suggested_email_name(bot_name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true; // trims leading dashes
    for c in bot_name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    let truncated: String = slug.chars().take(64).collect();
    let name = truncated.trim_end_matches('-');
    if parse_bot_email_name(name).is_ok() {
        name.to_string()
    } else {
        String::new()
    }
}

/// TS `BotEmailAddressSchema` (outer nullable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotEmailAddress {
    pub domain: String,
    /// Null until the owner claims a name.
    pub address: Option<String>,
}

/// One entry of TS `BotEmailAddressesSchema.addresses`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotEmailAddressEntry {
    pub bot_id: String,
    pub bot_name: String,
    pub address: String,
}

/// TS `BotEmailAddressesSchema` (outer nullable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotEmailAddresses {
    pub domain: String,
    pub addresses: Vec<BotEmailAddressEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_name_rules() {
        assert_eq!(
            parse_bot_email_name("  Chief-Bot "),
            Ok("chief-bot".to_string())
        );
        assert_eq!(parse_bot_email_name("a"), Err(BotEmailNameProblem::Length));
        assert_eq!(
            parse_bot_email_name("bad..name"),
            Err(BotEmailNameProblem::Characters)
        );
        assert_eq!(
            parse_bot_email_name("support-team"),
            Err(BotEmailNameProblem::Taken)
        );
        assert_eq!(
            parse_bot_email_name("rakazo1"),
            Err(BotEmailNameProblem::Taken)
        );
        assert_eq!(suggested_email_name("Research Helper!"), "research-helper");
        assert_eq!(
            normalize_bot_email_recipient("User@Example.COM"),
            Some("User@example.com".to_string())
        );
    }
}
