//! The three product mails (ACC-21 T1-T4): welcome,
//! model-credit, agent-import. TS sources:
//! `packages/auth/src/welcome-email.tsx`,
//! `packages/auth/src/model-connection-email.tsx`,
//! `packages/auth/src/agent-import-email.tsx`.

use crate::mailer::TransactionalEmail;

use super::copy::{EmailCopy, EmailCopyId};
use super::layout::{Block, Image, Inline, fill, render};
use super::locale::greeting;

/// Which joiner a list takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Conjunction,
    Disjunction,
}

/// (pair, middle, last) separators between list items,
/// per `Intl.ListFormat` (T4).
struct ListPattern {
    pair: &'static str,
    middle: &'static str,
    last: &'static str,
}

fn list_pattern(locale: &str, kind: ListKind) -> ListPattern {
    // (pair, middle, last) per locale and kind.
    let (pair, middle, last): (&'static str, &'static str, &'static str) = match (locale, kind) {
        ("ar", ListKind::Conjunction) => (" و", " و", " و"),
        ("ar", ListKind::Disjunction) => (" أو ", " أو ", " أو "),
        ("de", ListKind::Conjunction) => (" und ", ", ", " und "),
        ("de", ListKind::Disjunction) => (" oder ", ", ", " oder "),
        ("es", ListKind::Conjunction) => (" y ", ", ", " y "),
        ("es", ListKind::Disjunction) => (" o ", ", ", " o "),
        ("fr", ListKind::Conjunction) => (" et ", ", ", " et "),
        ("fr", ListKind::Disjunction) => (" ou ", ", ", " ou "),
        ("he", ListKind::Conjunction) => (" ו-", ", ", " ו-"),
        ("he", ListKind::Disjunction) => (" או ", ", ", " או "),
        ("hi", ListKind::Conjunction) => (" और ", ", ", ", और "),
        ("hi", ListKind::Disjunction) => (" या ", ", ", " या "),
        ("id", ListKind::Conjunction) => (" dan ", ", ", ", dan "),
        ("id", ListKind::Disjunction) => (" atau ", ", ", ", atau "),
        ("it", ListKind::Conjunction) => (" e ", ", ", " e "),
        ("it", ListKind::Disjunction) => (" o ", ", ", " o "),
        ("ja", ListKind::Conjunction) => ("、", "、", "、"),
        ("ja", ListKind::Disjunction) => ("または", "、", "、または"),
        ("ko", ListKind::Conjunction) => (" 및 ", ", ", " 및 "),
        ("ko", ListKind::Disjunction) => (" 또는 ", ", ", " 또는 "),
        ("nl", ListKind::Conjunction) => (" en ", ", ", " en "),
        ("nl", ListKind::Disjunction) => (" of ", ", ", " of "),
        ("pl", ListKind::Conjunction) => (" i ", ", ", " i "),
        ("pl", ListKind::Disjunction) => (" lub ", ", ", " lub "),
        ("pt-BR", ListKind::Conjunction) => (" e ", ", ", " e "),
        ("pt-BR", ListKind::Disjunction) => (" ou ", ", ", " ou "),
        ("ru", ListKind::Conjunction) => (" и ", ", ", " и "),
        ("ru", ListKind::Disjunction) => (" или ", ", ", " или "),
        ("tr", ListKind::Conjunction) => (" ve ", ", ", " ve "),
        ("tr", ListKind::Disjunction) => (" veya ", ", ", " veya "),
        ("uk", ListKind::Conjunction) => (" і ", ", ", " і "),
        ("uk", ListKind::Disjunction) => (" або ", ", ", " або "),
        ("zh-CN" | "zh-TW", ListKind::Conjunction) => ("和", "、", "和"),
        ("zh-CN" | "zh-TW", ListKind::Disjunction) => ("或", "、", "或"),
        (_, ListKind::Conjunction) => (" and ", ", ", ", and "),
        (_, ListKind::Disjunction) => (" or ", ", ", ", or "),
    };
    ListPattern { pair, middle, last }
}

/// Join rendered items the language's way (T4): two items take
/// the pair separator; three or more join with commas and the
/// final separator before the last item. Spanish `o` becomes
/// `u` before a last item starting with o (T4).
pub fn format_list(
    locale: &str,
    kind: ListKind,
    items: Vec<Vec<Inline>>,
    last_text: &str,
) -> Vec<Inline> {
    if items.is_empty() {
        return Vec::new();
    }
    if items.len() == 1 {
        return items.into_iter().next().unwrap();
    }
    let mut pattern = list_pattern(locale, kind);
    if locale == "es" && kind == ListKind::Disjunction && last_text.starts_with(['o', 'O']) {
        pattern.pair = " u ";
        pattern.last = " u ";
    }
    let mut out: Vec<Inline> = Vec::new();
    let total = items.len();
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            let separator = if total == 2 {
                pattern.pair
            } else if index == total - 1 {
                pattern.last
            } else {
                pattern.middle
            };
            out.push(Inline::Text(separator.to_string()));
        }
        out.extend(item);
    }
    out
}

/// Join plain item texts (for interpolation into a sentence).
pub fn format_list_plain(locale: &str, kind: ListKind, items: &[&str]) -> String {
    let rendered: Vec<Vec<Inline>> = items
        .iter()
        .map(|item| vec![Inline::Text((*item).to_string())])
        .collect();
    let joined = format_list(locale, kind, rendered, items.last().copied().unwrap_or(""));
    joined
        .iter()
        .map(|inline| match inline {
            Inline::Text(text) => text.clone(),
            Inline::Link { text, .. } => text.clone(),
        })
        .collect()
}

fn text_block(text: &str) -> Block {
    Block::Text(vec![Inline::Text(text.to_string())])
}

/// The welcome mail (T1): the greeting, the intro, three
/// numbered steps with the app links, the Discord link and
/// the GitHub star, the closing and the signature.
pub fn welcome(
    copy: &EmailCopy,
    user_name: &str,
    user_email: &str,
    unsubscribe_url: &str,
    locale: &str,
) -> Result<TransactionalEmail, String> {
    let id = EmailCopyId::Welcome;
    let subject = copy.text(id, locale, "subject", &[])?;
    let intro = copy.text(id, locale, "intro", &[])?;
    let apps_title = copy.text(id, locale, "appsTitle", &[])?;
    let apps_text = copy.text(id, locale, "apps", &[])?;
    let community_title = copy.text(id, locale, "communityTitle", &[])?;
    let community_text = copy.text(id, locale, "community", &[])?;
    let star_title = copy.text(id, locale, "starTitle", &[])?;
    let star_text = copy.text(id, locale, "star", &[])?;
    let star_link = copy.text(id, locale, "starLink", &[])?;
    let closing = copy.text(id, locale, "closing", &[])?;
    let signature = copy.text(id, locale, "signature", &[])?;
    let apps: [(&str, &str); 5] = [
        ("iPhone", "https://apps.apple.com/app/rakazo/id6801531099"),
        (
            "Android",
            "https://play.google.com/store/apps/details?id=com.rakazo.app",
        ),
        ("Mac", "https://rakazo.com/api/download?platform=mac"),
        (
            "Windows",
            "https://rakazo.com/api/download?platform=windows",
        ),
        ("Linux", "https://rakazo.com/api/download?platform=linux"),
    ];
    let platform_links: Vec<Vec<Inline>> = apps
        .iter()
        .map(|(name, url)| {
            vec![Inline::Link {
                text: (*name).to_string(),
                href: (*url).to_string(),
            }]
        })
        .collect();
    let platforms = format_list(locale, ListKind::Conjunction, platform_links, "Linux");
    let blocks = vec![
        text_block(&greeting(locale, user_name)),
        text_block(&intro),
        Block::Strong(vec![Inline::Text(format!("1. {apps_title}"))]),
        Block::Text(fill(&apps_text, &[("platforms", platforms)])),
        Block::Strong(vec![Inline::Text(format!("2. {community_title}"))]),
        Block::Text(fill(
            &community_text,
            &[(
                "discord",
                vec![Inline::Link {
                    text: "Discord".to_string(),
                    href: "https://discord.gg/RWwKa2Sn7h".to_string(),
                }],
            )],
        )),
        Block::Strong(vec![Inline::Text(format!("3. {star_title}"))]),
        Block::Text(fill(
            &star_text,
            &[(
                "star",
                vec![Inline::Link {
                    text: star_link,
                    href: "https://github.com/elie222/rakazo".to_string(),
                }],
            )],
        )),
        Block::Closing(vec![Inline::Text(closing)]),
        text_block(&signature),
    ];
    Ok(render(
        user_email,
        locale,
        &subject,
        &blocks,
        Some(unsubscribe_url),
        Some(Image {
            src: "https://rakazo.com/email/welcome.jpg",
            alt: "Rakazo",
        }),
    ))
}

/// The model-credit mail (T2).
pub fn model_credit(
    copy: &EmailCopy,
    user_name: &str,
    user_email: &str,
    web_origin: &str,
    unsubscribe_url: &str,
    locale: &str,
) -> Result<TransactionalEmail, String> {
    let id = EmailCopyId::ModelCredit;
    let subject = copy.text(id, locale, "subject", &[])?;
    let intro = copy.text(id, locale, "intro", &[])?;
    let button = copy.text(id, locale, "button", &[])?;
    let connect = copy.text(id, locale, "connect", &[])?;
    let origin = web_origin.trim_end_matches('/');
    let blocks = vec![
        text_block(&greeting(locale, user_name)),
        text_block(&intro),
        Block::Button {
            label: button,
            href: format!("{origin}/app"),
        },
        Block::Text(vec![Inline::Link {
            text: connect,
            href: format!("{origin}/app/sign-in?next=%2Fonboarding%2Fmodel"),
        }]),
    ];
    Ok(render(
        user_email,
        locale,
        &subject,
        &blocks,
        Some(unsubscribe_url),
        None,
    ))
}

/// The agent-import mail (T3).
pub fn agent_import(
    copy: &EmailCopy,
    user_name: &str,
    user_email: &str,
    web_origin: &str,
    unsubscribe_url: &str,
    locale: &str,
) -> Result<TransactionalEmail, String> {
    let id = EmailCopyId::AgentImport;
    let subject = copy.text(id, locale, "subject", &[])?;
    let assistants = format_list_plain(
        locale,
        ListKind::Disjunction,
        &["Grok Bot", "Hermes", "OpenClaw"],
    );
    let intro = copy.text(id, locale, "intro", &[("assistants", assistants.as_str())])?;
    let other = copy.text(id, locale, "other", &[])?;
    let button = copy.text(id, locale, "button", &[])?;
    let origin = web_origin.trim_end_matches('/');
    let blocks = vec![
        text_block(&greeting(locale, user_name)),
        text_block(&intro),
        text_block(&other),
        Block::Button {
            label: button,
            href: format!("{origin}/app/sign-in?next=%2Fapp%3Fimport"),
        },
    ];
    Ok(render(
        user_email,
        locale,
        &subject,
        &blocks,
        Some(unsubscribe_url),
        None,
    ))
}

/// The referral mail (ACC-22 R7): the invited-trial weeks in
/// the body, the app link, and the unsubscribe link.
pub fn referral(
    copy: &EmailCopy,
    user_name: &str,
    user_email: &str,
    app_url: &str,
    unsubscribe_url: &str,
    locale: &str,
) -> Result<TransactionalEmail, String> {
    let id = EmailCopyId::Referral;
    let subject = copy.text(id, locale, "subject", &[])?;
    let weeks = rakazo_contracts::billing::INVITED_TRIAL_WEEKS.to_string();
    let body = copy.text(id, locale, "body", &[("weeks", weeks.as_str())])?;
    let link = copy.text(id, locale, "link", &[])?;
    let after_link = copy.text(id, locale, "afterLink", &[])?;
    let signature = copy.text(id, locale, "signature", &[])?;
    let blocks = vec![
        text_block(&greeting(locale, user_name)),
        Block::Text(vec![
            Inline::Text(body),
            Inline::Text(" ".to_string()),
            Inline::Link {
                text: link,
                href: app_url.to_string(),
            },
            Inline::Text(" ".to_string()),
            Inline::Text(after_link),
        ]),
        text_block(&signature),
    ];
    Ok(render(
        user_email,
        locale,
        &subject,
        &blocks,
        Some(unsubscribe_url),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(items: &[&str], locale: &str, kind: ListKind) -> String {
        format_list_plain(locale, kind, items)
    }

    #[test]
    fn list_patterns_match_intl() {
        // Plan test 6 (T4 rows), as Node's Intl.ListFormat prints them.
        assert_eq!(plain(&["A", "B"], "en", ListKind::Conjunction), "A and B");
        assert_eq!(
            plain(&["A", "B", "C"], "en", ListKind::Conjunction),
            "A, B, and C"
        );
        assert_eq!(
            plain(&["A", "B", "C"], "en", ListKind::Disjunction),
            "A, B, or C"
        );
        assert_eq!(plain(&["A", "B"], "de", ListKind::Conjunction), "A und B");
        assert_eq!(
            plain(&["A", "B", "C"], "de", ListKind::Conjunction),
            "A, B und C"
        );
        assert_eq!(plain(&["A", "B"], "ar", ListKind::Conjunction), "A وB");
        assert_eq!(
            plain(&["A", "B", "C"], "ar", ListKind::Disjunction),
            "A أو B أو C"
        );
        assert_eq!(plain(&["A", "B"], "he", ListKind::Conjunction), "A ו-B");
        assert_eq!(
            plain(&["A", "B", "C"], "he", ListKind::Conjunction),
            "A, B ו-C"
        );
        assert_eq!(plain(&["A", "B"], "hi", ListKind::Conjunction), "A और B");
        assert_eq!(
            plain(&["A", "B", "C"], "hi", ListKind::Conjunction),
            "A, B, और C"
        );
        assert_eq!(plain(&["A", "B"], "ja", ListKind::Conjunction), "A、B");
        assert_eq!(
            plain(&["A", "B", "C"], "ja", ListKind::Disjunction),
            "A、B、またはC"
        );
        assert_eq!(plain(&["A", "B"], "zh-CN", ListKind::Conjunction), "A和B");
        assert_eq!(
            plain(&["A", "B", "C"], "zh-CN", ListKind::Conjunction),
            "A、B和C"
        );
        assert_eq!(plain(&["A", "B"], "ko", ListKind::Disjunction), "A 또는 B");
        assert_eq!(plain(&["A"], "en", ListKind::Conjunction), "A");
        assert_eq!(plain(&[], "en", ListKind::Conjunction), "");
        // Spanish o before an o-initial last item becomes u.
        assert_eq!(
            plain(
                &["Grok Bot", "Hermes", "OpenClaw"],
                "es",
                ListKind::Disjunction
            ),
            "Grok Bot, Hermes u OpenClaw"
        );
        assert_eq!(
            plain(
                &["Grok Bot", "Hermes", "Slack"],
                "es",
                ListKind::Disjunction
            ),
            "Grok Bot, Hermes o Slack"
        );
    }
}
