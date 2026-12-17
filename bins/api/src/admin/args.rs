//! Argument parsing for `rakazo_admin` (OPS-3, P1/P2): pure,
//! runs before any settings are read or the database is
//! opened. TS source: `apps/api/src/cli/admin/commands.ts`
//! (`parseAdminArgs`, `ADMIN_USAGE`) plus the standalone
//! `bot-email-policy.ts` argument rules, unified here as
//! `bot email-policy …` commands per the OPS-3 plan.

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
        2..=4 => {
            bytes[0] != b'0'
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_digit())
        }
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

    let def = COMMANDS.iter().find(|def| {
        words.len() >= def.path.len()
            && words[..def.path.len()] == def.path[..]
    })?;
    let allowed: Vec<String> = std::iter::once("json".to_owned())
        .chain(def.flags.iter().map(|flag| flag.to_string()))
        .map(|name| format!("--{name}"))
        .collect();
    if flags.iter().any(|flag| !allowed.iter().any(|ok| ok == flag)) {
        return None;
    }
    let json = flags.contains(&"--json");
    let args = &words[def.path.len()..];
    let command = parse_command(
        def.path,
        args,
        flags.contains(&"--rotate"),
        flags.contains(&"--confirm"),
    )?;
    Some(Invocation { command, json })
}

fn parse_command(
    path: &[&str],
    args: &[&str],
    rotate: bool,
    confirm: bool,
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
                    let recipient = rakazo_contracts::bots_email::normalize_bot_email_recipient(
                        raw.trim(),
                    )?;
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
        assert!(parse(&argv(&["bot", "email-policy", "status", "a@b.c", "--rotate"])).is_none());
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
