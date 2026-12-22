//! Argument parsing for `rakazo_admin` (OPS-3, P1/P2): pure,
//! runs before any settings are read or the database is
//! opened. TS source: `apps/api/src/cli/admin/commands.ts`
//! (`parseAdminArgs`, `ADMIN_USAGE`) plus the standalone
//! `bot-email-policy.ts` argument rules, unified here as
//! `bot email-policy …` commands per the OPS-3 plan.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

use rakazo_contracts::billing::ByokTier;

use super::account::{AccountTarget, target as account_target};

/// The Rust twin of the `bot email-policy` actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailPolicyAction {
    Status,
    Limit,
    Replies,
    Allow,
    Deny,
}

impl EmailPolicyAction {
    pub fn word(self) -> &'static str {
        match self {
            EmailPolicyAction::Status => "status",
            EmailPolicyAction::Limit => "limit",
            EmailPolicyAction::Replies => "replies",
            EmailPolicyAction::Allow => "allow",
            EmailPolicyAction::Deny => "deny",
        }
    }
}

/// One parsed, validated command invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    BotEmailPolicy {
        action: EmailPolicyAction,
        email: String,
        /// `limit` value, `replies` on/off, or the allow/deny
        /// recipient (already normalised).
        value: Option<EmailPolicyValue>,
    },
    BotWebhookKey {
        bot_id: String,
        rotate: bool,
    },
    AccountDelete {
        email: String,
        confirm: bool,
    },
    /// `credit-cap set <email> <total-usd>`.
    CreditCapSet {
        email: String,
        cap_micros: i64,
    },
    /// `credit-cap clear <email>`.
    CreditCapClear {
        email: String,
    },
    /// `credit-cap status <email>`.
    CreditCapStatus {
        email: String,
    },
    /// `computer-allowance grant <organization-id> <extra-usd>`.
    ComputerAllowanceGrant {
        organization_id: String,
        extra_cents: i64,
    },
    /// `computer-allowance status <organization-id>`.
    ComputerAllowanceStatus {
        organization_id: String,
    },
    /// `access grant <email> <free-months> [tier]`.
    AccessGrant {
        email: String,
        free_months: i64,
        tier: Option<ByokTier>,
    },
    /// `billing cancel <email> [<organization-id>] [--confirm]`.
    BillingCancel {
        email: String,
        organization_id: Option<String>,
        confirm: bool,
    },
    /// `billing refund <email> [<invoice>] [--full] [--confirm]`.
    BillingRefund {
        email: String,
        invoice: Option<String>,
        full: bool,
        confirm: bool,
    },
    /// `billing analytics-backfill [--dry-run]`.
    BillingAnalyticsBackfill {
        dry_run: bool,
    },
    /// `billing model-credit-requeue <started-after> [<started-before>] [--dry-run]`.
    BillingModelCreditRequeue {
        started_after: DateTime<Utc>,
        started_before: Option<DateTime<Utc>>,
        dry_run: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmailPolicyValue {
    Limit(u32),
    Replies(bool),
    Recipient(String),
}

/// A parsed invocation: the command plus the global `--json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub command: Command,
    pub json: bool,
}

struct CommandDef {
    path: &'static [&'static str],
    usage: &'static str,
    flags: &'static [&'static str],
}

/// The command table. Later packages add rows here (OPS-4,
/// OPS-5, OPS-7, OPS-8, BIL-20, ORG-20, ACC-25); the usage
/// text sorts the rows by their words (P2).
static COMMANDS: &[CommandDef] = &[
    CommandDef {
        path: &["bot", "email-policy", "allow"],
        usage: "<email> <recipient>",
        flags: &[],
    },
    CommandDef {
        path: &["bot", "email-policy", "deny"],
        usage: "<email> <recipient>",
        flags: &[],
    },
    CommandDef {
        path: &["bot", "email-policy", "limit"],
        usage: "<email> <n>",
        flags: &[],
    },
    CommandDef {
        path: &["bot", "email-policy", "replies"],
        usage: "<email> on|off",
        flags: &[],
    },
    CommandDef {
        path: &["bot", "email-policy", "status"],
        usage: "<email>",
        flags: &[],
    },
    CommandDef {
        path: &["bot", "webhook-key"],
        usage: "<bot-id> [--rotate]",
        flags: &["rotate"],
    },
    CommandDef {
        path: &["account", "delete"],
        usage: "<email> [--confirm]",
        flags: &["confirm"],
    },
    CommandDef {
        path: &["credit-cap", "set"],
        usage: "<email> <total-usd>",
        flags: &[],
    },
    CommandDef {
        path: &["credit-cap", "clear"],
        usage: "<email>",
        flags: &[],
    },
    CommandDef {
        path: &["credit-cap", "status"],
        usage: "<email>",
        flags: &[],
    },
    CommandDef {
        path: &["computer-allowance", "grant"],
        usage: "<organization-id> <extra-usd>",
        flags: &[],
    },
    CommandDef {
        path: &["computer-allowance", "status"],
        usage: "<organization-id>",
        flags: &[],
    },
    CommandDef {
        path: &["access", "grant"],
        usage: "<email> <free-months> [tier]",
        flags: &[],
    },
    CommandDef {
        path: &["billing", "cancel"],
        usage: "<email> [<organization-id>] [--confirm]",
        flags: &["confirm"],
    },
    CommandDef {
        path: &["billing", "refund"],
        usage: "<email> [<invoice>] [--full] [--confirm]",
        flags: &["confirm", "full"],
    },
    CommandDef {
        path: &["billing", "analytics-backfill"],
        usage: "[--dry-run]",
        flags: &["dry-run"],
    },
    CommandDef {
        path: &["billing", "model-credit-requeue"],
        usage: "<started-after> [<started-before>] [--dry-run]",
        flags: &["dry-run"],
    },
];

/// The usage text (P2): header line, then one line per
/// command in alphabetical order of its words.
pub fn usage_text() -> String {
    let mut rows: Vec<String> = COMMANDS
        .iter()
        .map(|def| format!("{} {}", def.path.join(" "), def.usage))
        .collect();
    rows.sort();
    format!(
        "Usage: rakazo_admin <command> [--json]\n  {}\n",
        rows.join("\n  ")
    )
}

/// The email form of an account target (BIL-20
/// commands take an email; ids are usage errors).
fn arg_email(value: &str) -> Option<String> {
    match account_target(value) {
        Some(AccountTarget::Email(email)) => Some(email),
        _ => None,
    }
}

/// `^(0|[1-9]\d{0,4})(\.\d{1,6})?$` read as
/// microdollars, at most $10,000 (CLI-16).
fn cap_micros(text: &str) -> Option<i64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    if whole.is_empty()
        || whole.len() > 5
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || (whole.len() > 1 && whole.starts_with('0'))
    {
        return None;
    }
    let fraction_micros = match fraction {
        Some(fraction)
            if (1..=6).contains(&fraction.len())
                && fraction.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let padded = format!("{fraction:0<6}");
            padded.parse::<i64>().ok()?
        }
        Some(_) => return None,
        None => 0,
    };
    let micros = whole.parse::<i64>().ok()? * 1_000_000 + fraction_micros;
    (micros <= 10_000_000_000).then_some(micros)
}

/// `^(?:0|[1-9]\d{0,4})(?:\.\d{1,2})?$` read as
/// cents, from one cent to $10,000 (CLI-17).
fn allowance_cents(text: &str) -> Option<i64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    if whole.is_empty()
        || whole.len() > 5
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || (whole.len() > 1 && whole.starts_with('0'))
    {
        return None;
    }
    let fraction_cents = match fraction {
        Some(fraction)
            if (1..=2).contains(&fraction.len())
                && fraction.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let padded = format!("{fraction:0<2}");
            padded.parse::<i64>().ok()?
        }
        Some(_) => return None,
        None => 0,
    };
    let cents = whole.parse::<i64>().ok()? * 100 + fraction_cents;
    (1..=1_000_000).contains(&cents).then_some(cents)
}

/// `^\d{1,2}$` read as free months, 1 to 12.
fn free_months(text: &str) -> Option<i64> {
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let months: i64 = text.parse().ok()?;
    (1..=12).contains(&months).then_some(months)
}

fn byok_tier(text: &str) -> Option<ByokTier> {
    match text {
        "standard" => Some(ByokTier::Standard),
        "pro" => Some(ByokTier::Pro),
        "max" => Some(ByokTier::Max),
        "ultra" => Some(ByokTier::Ultra),
        _ => None,
    }
}

/// An ISO instant (`...Z`, naive datetime, or date
/// at UTC midnight); anything else is a usage error.
fn iso_instant(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    if let Ok(parsed) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S") {
        return Some(parsed.and_utc());
    }
    if let Ok(parsed) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return parsed.and_hms_opt(0, 0, 0).map(|naive| naive.and_utc());
    }
    None
}

/// `^[A-Za-z0-9_-]{1,128}$` (P5 ids, W1 bot ids).
pub fn is_id_form(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The `limit` argument form (E1): `^(?:0|[1-9][0-9]{0,3})$`
/// and at most 1000.
fn parse_limit(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    let well_formed = match bytes.len() {
        1 => bytes[0].is_ascii_digit(),
        2..=4 => bytes[0] != b'0' && bytes.iter().all(|byte| byte.is_ascii_digit()),
        _ => false,
    };
    if !well_formed {
        return None;
    }
    let parsed: u32 = value.parse().ok()?;
    (parsed <= 1000).then_some(parsed)
}

/// Parse `argv` (program name already removed) into an
/// invocation, or `None` for any usage error (P1): unknown
/// command or flag, a flag of another command, or the wrong
/// number or form of arguments. Flags are switches and may
/// stand anywhere; the first non-flag words choose the
/// command.
pub fn parse(argv: &[String]) -> Option<Invocation> {
    let words: Vec<&str> = argv
        .iter()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let flags: Vec<&str> = argv
        .iter()
        .map(String::as_str)
        .filter(|arg| arg.starts_with('-'))
        .collect();

    let def = COMMANDS
        .iter()
        .find(|def| words.len() >= def.path.len() && words[..def.path.len()] == def.path[..])?;
    let allowed: Vec<String> = std::iter::once("json".to_owned())
        .chain(def.flags.iter().map(|flag| flag.to_string()))
        .map(|name| format!("--{name}"))
        .collect();
    if flags
        .iter()
        .any(|flag| !allowed.iter().any(|ok| ok == flag))
    {
        return None;
    }
    let json = flags.contains(&"--json");
    let args = &words[def.path.len()..];
    let command = parse_command(
        def.path,
        args,
        flags.contains(&"--rotate"),
        flags.contains(&"--confirm"),
        flags.contains(&"--full"),
        flags.contains(&"--dry-run"),
    )?;
    Some(Invocation { command, json })
}

fn parse_command(
    path: &[&str],
    args: &[&str],
    rotate: bool,
    confirm: bool,
    full: bool,
    dry_run: bool,
) -> Option<Command> {
    match path {
        ["bot", "email-policy", action] => {
            let action = match *action {
                "status" => EmailPolicyAction::Status,
                "limit" => EmailPolicyAction::Limit,
                "replies" => EmailPolicyAction::Replies,
                "allow" => EmailPolicyAction::Allow,
                "deny" => EmailPolicyAction::Deny,
                _ => return None,
            };
            let (email, rest) = args.split_first()?;
            let value = match action {
                EmailPolicyAction::Status => {
                    if !rest.is_empty() {
                        return None;
                    }
                    None
                }
                EmailPolicyAction::Limit => {
                    let [raw] = rest else { return None };
                    Some(EmailPolicyValue::Limit(parse_limit(raw)?))
                }
                EmailPolicyAction::Replies => {
                    let [raw] = rest else { return None };
                    match *raw {
                        "on" => Some(EmailPolicyValue::Replies(true)),
                        "off" => Some(EmailPolicyValue::Replies(false)),
                        _ => return None,
                    }
                }
                EmailPolicyAction::Allow | EmailPolicyAction::Deny => {
                    let [raw] = rest else { return None };
                    let recipient =
                        rakazo_contracts::bots_email::normalize_bot_email_recipient(raw.trim())?;
                    Some(EmailPolicyValue::Recipient(recipient))
                }
            };
            Some(Command::BotEmailPolicy {
                action,
                email: (*email).to_owned(),
                value,
            })
        }
        ["bot", "webhook-key"] => {
            let [bot_id] = args else { return None };
            if !is_id_form(bot_id) {
                return None;
            }
            Some(Command::BotWebhookKey {
                bot_id: (*bot_id).to_owned(),
                rotate,
            })
        }
        ["account", "delete"] => {
            let [address] = args else { return None };
            let email = match super::account::target(address) {
                Some(super::account::AccountTarget::Email(email)) => email,
                _ => return None,
            };
            Some(Command::AccountDelete { email, confirm })
        }
        ["credit-cap", "set"] => {
            let [address, total] = args else { return None };
            Some(Command::CreditCapSet {
                email: arg_email(address)?,
                cap_micros: cap_micros(total)?,
            })
        }
        ["credit-cap", "clear"] => {
            let [address] = args else { return None };
            Some(Command::CreditCapClear {
                email: arg_email(address)?,
            })
        }
        ["credit-cap", "status"] => {
            let [address] = args else { return None };
            Some(Command::CreditCapStatus {
                email: arg_email(address)?,
            })
        }
        ["computer-allowance", "grant"] => {
            let [organization_id, extra] = args else {
                return None;
            };
            if !is_id_form(organization_id) {
                return None;
            }
            Some(Command::ComputerAllowanceGrant {
                organization_id: (*organization_id).to_owned(),
                extra_cents: allowance_cents(extra)?,
            })
        }
        ["computer-allowance", "status"] => {
            let [organization_id] = args else { return None };
            if !is_id_form(organization_id) {
                return None;
            }
            Some(Command::ComputerAllowanceStatus {
                organization_id: (*organization_id).to_owned(),
            })
        }
        ["access", "grant"] => {
            let (address, months, tier) = match args {
                [address, months] => (address, months, None),
                [address, months, tier] => (address, months, Some(tier)),
                _ => return None,
            };
            let tier = match tier {
                Some(text) => Some(byok_tier(text)?),
                None => None,
            };
            Some(Command::AccessGrant {
                email: arg_email(address)?,
                free_months: free_months(months)?,
                tier,
            })
        }
        ["billing", "cancel"] => {
            if args.len() > 2 {
                return None;
            }
            Some(Command::BillingCancel {
                email: arg_email(args.first()?)?,
                organization_id: args
                    .get(1)
                    .and_then(|id| is_id_form(id).then_some((*id).to_owned())),
                confirm,
            })
        }
        ["billing", "refund"] => {
            if args.len() > 2 {
                return None;
            }
            let invoice = args
                .get(1)
                .and_then(|id| is_id_form(id).then_some((*id).to_owned()));
            if confirm && invoice.is_none() {
                return None;
            }
            Some(Command::BillingRefund {
                email: arg_email(args.first()?)?,
                invoice,
                full,
                confirm,
            })
        }
        ["billing", "analytics-backfill"] => {
            if !args.is_empty() {
                return None;
            }
            Some(Command::BillingAnalyticsBackfill { dry_run })
        }
        ["billing", "model-credit-requeue"] => {
            if args.len() > 2 {
                return None;
            }
            Some(Command::BillingModelCreditRequeue {
                started_after: iso_instant(args.first()?)?,
                started_before: match args.get(1) {
                    Some(text) => Some(iso_instant(text)?),
                    None => None,
                },
                dry_run,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn usage_lists_commands_alphabetically() {
        let usage = usage_text();
        assert!(usage.starts_with("Usage: rakazo_admin <command> [--json]\n"));
        let rows: Vec<&str> = usage.lines().skip(1).collect();
        let mut sorted = rows.clone();
        sorted.sort();
        assert_eq!(rows, sorted);
        assert!(rows.contains(&"  bot webhook-key <bot-id> [--rotate]"));
    }

    #[test]
    fn flags_may_stand_anywhere_and_repeat() {
        let inv = parse(&argv(&[
            "--json",
            "bot",
            "webhook-key",
            "b1",
            "--rotate",
            "--json",
        ]))
        .expect("parses");
        assert!(inv.json);
        assert_eq!(
            inv.command,
            Command::BotWebhookKey {
                bot_id: "b1".to_owned(),
                rotate: true
            }
        );
    }

    #[test]
    fn unknown_and_foreign_flags_are_usage_errors() {
        assert!(
            parse(&argv(&[
                "bot",
                "email-policy",
                "status",
                "a@b.c",
                "--rotate"
            ]))
            .is_none()
        );
        assert!(parse(&argv(&["bot", "webhook-key", "b1", "--bogus"])).is_none());
        assert!(parse(&argv(&["bot", "webhook-key", "-r"])).is_none());
        assert!(parse(&argv(&["nope"])).is_none());
        assert!(parse(&argv(&[])).is_none());
    }

    #[test]
    fn limit_form_matches_e1() {
        for good in ["0", "7", "42", "999", "1000"] {
            assert!(parse_limit(good).is_some(), "{good}");
        }
        for bad in ["1001", "01", "00", "-1", "1.5", "", "10000"] {
            assert!(parse_limit(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn id_form_matches_p5() {
        assert!(is_id_form("a_B-9"));
        assert!(!is_id_form(""));
        assert!(!is_id_form("has space"));
        assert!(!is_id_form(&"x".repeat(129)));
    }
}
