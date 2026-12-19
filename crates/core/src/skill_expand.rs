//! Skill mention expansion in prompts (MEM-19 W8).
//! TS source: `packages/core/src/skills/agent-skill.ts`
//! (`expandSkillReferencesInPrompt`, `extractForcedSkillName`,
//! `extractRoutineSkillMentions`, `findSkillByName`) and
//! `agent-skill.prompt.ts` (`formatForcedSkillPrompt`).
//!
//! A forced `/Name` (or `Use skill: Name`) at the start expands to
//! the skill body; `@Name` mentions inside a routine prompt expand
//! the same way and the mention token is stripped. Expansion is
//! idempotent: a prompt a prior pass already expanded is returned
//! with its leading whitespace trimmed.

/// One catalog skill as expansion sees it: a name and its full
/// `SKILL.md` content (TS `SkillRecord` pick).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillMentionRecord {
    pub name: String,
    pub content: String,
}

// Boundary classes from TS `ROUTINE_SKILL_LEAD` / `ROUTINE_SKILL_END`.
fn is_lead(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | ','
                | '，'
                | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '【'
                | '「'
                | '『'
                | '《'
        )
}

fn is_end(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | '.'
                | ')'
                | '，'
                | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
                | '」'
                | '』'
                | '》'
        )
}

/// TS `findSkillByName`: case-insensitive, trimmed both sides.
pub fn find_skill_by_name<'a>(
    skills: &'a [SkillMentionRecord],
    name: &str,
) -> Option<&'a SkillMentionRecord> {
    let needle = name.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    skills
        .iter()
        .find(|skill| skill.name.trim().to_lowercase() == needle)
}

fn format_forced_skill_prompt(name: &str, content: &str, rest: Option<&str>) -> String {
    let mut parts = vec![
        format!("Use skill: {name}"),
        String::new(),
        content.trim().to_owned(),
    ];
    if let Some(trailing) = rest {
        let trailing = trailing.trim();
        if !trailing.is_empty() {
            parts.push(String::new());
            parts.push(trailing.to_owned());
        }
    }
    parts.join("\n")
}

/// TS `extractForcedSkillName`: a composer-forced skill (`/Name` or
/// `Use skill: Name`) at the start of the (trimmed) prompt.
/// Returns the skill name and the rest of the prompt after the
/// match, leading whitespace trimmed.
fn extract_forced_skill_name(prompt: &str) -> Option<(String, String)> {
    let text = prompt.trim_start();
    // FORCE_SKILL_PREFIX: ^(?:/|use\s+skill:\s*)([^\n]*) case-insensitive.
    if let Some(rest) = text.strip_prefix('/') {
        return forced_name_and_rest(text, rest);
    }
    extract_forced_use_skill(text)
}

fn extract_forced_use_skill(text: &str) -> Option<(String, String)> {
    let mut idx = 0usize;
    let bytes = text.as_bytes();
    let take = |idx: &mut usize, needle: &[u8]| -> bool {
        if bytes.len() >= *idx + needle.len()
            && bytes[*idx..*idx + needle.len()]
                .iter()
                .zip(needle)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            *idx += needle.len();
            true
        } else {
            false
        }
    };
    if !take(&mut idx, b"use") {
        return None;
    }
    let ws_start = idx;
    while idx < bytes.len() && (bytes[idx] as char).is_whitespace() {
        idx += 1;
    }
    if idx == ws_start {
        return None;
    }
    if !take(&mut idx, b"skill:") {
        return None;
    }
    while idx < bytes.len() && (bytes[idx] as char).is_whitespace() {
        idx += 1;
    }
    forced_name_and_rest(text, &text[idx..])
}

fn forced_name_and_rest(text: &str, after_prefix: &str) -> Option<(String, String)> {
    let line_end = after_prefix.find('\n').unwrap_or(after_prefix.len());
    let capture = &after_prefix[..line_end];
    let name = capture.trim().trim_start_matches('/').trim();
    if name.is_empty() || name.chars().count() > 80 {
        return None;
    }
    // Avoid treating `/` settings actions as skills
    // (TS: /^(chat\s+settings|settings:)/i on the whole name).
    let name_lower = name.to_lowercase();
    if name_lower.starts_with("settings:") {
        return None;
    }
    if let Some(after_chat) = name_lower.strip_prefix("chat") {
        let after_ws = after_chat.trim_start();
        if after_ws.len() < after_chat.len() && after_ws.starts_with("settings") {
            return None;
        }
    }
    let consumed = text.len() - after_prefix.len() + line_end;
    let rest = text[consumed..].trim_start().to_owned();
    Some((name.to_owned(), rest))
}

fn rest_already_includes_skill_content(rest: &str, content: &str) -> bool {
    let trimmed_rest = rest.trim();
    let trimmed_content = content.trim();
    if trimmed_content.is_empty() {
        return false;
    }
    trimmed_rest == trimmed_content
        || trimmed_rest.starts_with(&format!("{trimmed_content}\n"))
        || trimmed_rest.starts_with(&format!("{trimmed_content}\r\n"))
}

/// Mentions of catalog names in `prompt`, longest name first (TS
/// `extractRoutineSkillMentions` with `knownNames`): each mention is
/// matched once so a longer name does not also select its prefix.
fn extract_routine_skill_mentions(prompt: &str, known_names: &[String]) -> Vec<String> {
    let mut sorted: Vec<String> = known_names
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    sorted.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));
    if sorted.is_empty() {
        return Vec::new();
    }
    let prompt_chars: Vec<char> = prompt.chars().collect();
    let mut mentioned = vec![false; sorted.len()];
    let mut i = 0usize;
    while i < prompt_chars.len() {
        if prompt_chars[i] == '@' && (i == 0 || is_lead(prompt_chars[i - 1])) {
            let mut matched: Option<(usize, usize)> = None;
            for (index, name) in sorted.iter().enumerate() {
                let name_chars: Vec<char> = name.chars().collect();
                let end = i + 1 + name_chars.len();
                if end > prompt_chars.len() {
                    continue;
                }
                let same = prompt_chars[i + 1..end]
                    .iter()
                    .zip(&name_chars)
                    .all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()));
                if !same {
                    continue;
                }
                if end < prompt_chars.len() && !is_end(prompt_chars[end]) {
                    continue;
                }
                matched = Some((index, end));
                break;
            }
            if let Some((index, end)) = matched {
                mentioned[index] = true;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    let mut found = Vec::new();
    let mut seen_lower: Vec<String> = Vec::new();
    for (index, name) in sorted.iter().enumerate() {
        let key = name.to_lowercase();
        if !mentioned[index] || seen_lower.contains(&key) {
            continue;
        }
        seen_lower.push(key);
        found.push(name.clone());
    }
    found
}

/// TS `stripRoutineSkillMention`: remove `@name` tokens (adjacent
/// repeats share a separator, cleaned once) and the whitespace
/// seam around them.
fn strip_routine_skill_mention(prompt: &str, name: &str) -> String {
    let chars: Vec<char> = prompt.chars().collect();
    let token: Vec<char> = format!("@{name}").chars().collect();
    let matches_token = |at: usize, chars: &[char]| -> bool {
        at + token.len() <= chars.len()
            && chars[at..at + token.len()]
                .iter()
                .zip(&token)
                .all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
    };
    let mut parts: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let lead_ok = i == 0 || is_lead(chars[i - 1]);
        if !(lead_ok && matches_token(i, &chars)) {
            i += 1;
            continue;
        }
        // One mention: the token plus adjacent repeats joined by [ \t]+.
        let start_body = i;
        let mut end = i + token.len();
        loop {
            let mut j = end;
            let mut spaces = 0usize;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                j += 1;
                spaces += 1;
            }
            if spaces > 0 && matches_token(j, &chars) {
                end = j + token.len();
            } else {
                break;
            }
        }
        let mut left = start_body;
        let mut right = end;
        while left > cursor && (chars[left - 1] == ' ' || chars[left - 1] == '\t') {
            left -= 1;
        }
        while right < chars.len() && (chars[right] == ' ' || chars[right] == '\t') {
            right += 1;
        }
        let before: String = chars[left..start_body].iter().collect();
        let after: String = chars[end..right].iter().collect();
        let has_left_text = left > 0 && chars[left - 1] != '\n' && chars[left - 1] != '\r';
        let has_right_text = right < chars.len() && chars[right] != '\n' && chars[right] != '\r';
        let separator = if has_right_text {
            if has_left_text {
                if !before.is_empty() && !after.is_empty() {
                    " ".to_owned()
                } else if !before.is_empty() {
                    before.clone()
                } else {
                    after.clone()
                }
            } else {
                before.clone()
            }
        } else {
            String::new()
        };
        parts.push(chars[cursor..left].iter().collect());
        parts.push(separator);
        cursor = right;
        i = right;
    }
    parts.push(chars[cursor..].iter().collect());
    parts.concat()
}

/// Expand forced `/Name` or routine `@Name` mentions into full skill
/// bodies for the task prompt (TS `expandSkillReferencesInPrompt`).
pub fn expand_skill_references_in_prompt(prompt: &str, skills: &[SkillMentionRecord]) -> String {
    if let Some((name, rest)) = extract_forced_skill_name(prompt)
        && let Some(skill) = find_skill_by_name(skills, &name)
    {
        // Routines expand at fire time into `Use skill: …`; run
        // time expands again — stay idempotent.
        if rest_already_includes_skill_content(&rest, &skill.content) {
            return prompt.trim_start().to_owned();
        }
        return format_forced_skill_prompt(&skill.name, &skill.content, Some(&rest));
    }
    let known_names: Vec<String> = skills.iter().map(|skill| skill.name.clone()).collect();
    let mentions = extract_routine_skill_mentions(prompt, &known_names);
    if mentions.is_empty() {
        return prompt.to_owned();
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut remaining = prompt.to_owned();
    for mention in &mentions {
        let Some(skill) = find_skill_by_name(skills, mention) else {
            continue;
        };
        blocks.push(format_forced_skill_prompt(
            &skill.name,
            &skill.content,
            None,
        ));
        // Strip the @mention token so the agent is not confused by a
        // dangling pointer.
        remaining = strip_routine_skill_mention(&remaining, mention);
    }
    if blocks.is_empty() {
        return prompt.to_owned();
    }
    blocks.push(remaining);
    blocks
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<String>>()
        .join("\n\n")
}

fn yaml_scalar(value: &str) -> String {
    let needs_quotes = value.contains(": ")
        || value.starts_with(['"', '\'', '#', '-', '?', ':'])
        || value.contains('#');
    if needs_quotes {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

/// TS `buildSkillMd` for the fixed built-in entries: frontmatter
/// with name and description, then the body.
fn build_skill_md(name: &str, description: &str, body: &str) -> String {
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    format!(
        "---\nname: {}\ndescription: {}\n---\n{}",
        yaml_scalar(name),
        yaml_scalar(description),
        if body.starts_with('\n') {
            body.to_owned()
        } else {
            format!("\n{body}")
        }
    )
}

const RAKAZO_DOCS: &[(&str, &str)] = &[
    (
        "Getting started, first bot, what Rakazo does",
        "https://rakazo.com/docs.md",
    ),
    (
        "Creating bots, chatting, bot settings, sidebar, search",
        "https://rakazo.com/docs/bots-and-chats.md",
    ),
    (
        "Importing an OpenClaw, Hermes, Grok Bot or ChatGPT agent",
        "https://rakazo.com/docs/import-an-agent.md",
    ),
    (
        "Connecting apps and integrations (Gmail, GitHub, MCP tools)",
        "https://rakazo.com/docs/integrations.md",
    ),
    (
        "Slack, Telegram, WhatsApp and other chat apps",
        "https://rakazo.com/docs/messaging-apps.md",
    ),
    (
        "Routines, schedules and triggers",
        "https://rakazo.com/docs/routines.md",
    ),
    (
        "The bot's computer, files, using your own computer",
        "https://rakazo.com/docs/computer.md",
    ),
    ("Memory", "https://rakazo.com/docs/memory.md"),
    ("Skills", "https://rakazo.com/docs/skills.md"),
    (
        "Approvals, Allow and Block lists",
        "https://rakazo.com/docs/approvals.md",
    ),
    (
        "Group chats, bots working together, subagents",
        "https://rakazo.com/docs/groups.md",
    ),
    (
        "Voice, calls, spoken replies",
        "https://rakazo.com/docs/voice-and-calls.md",
    ),
    (
        "Models, providers, API keys, fallbacks, usage",
        "https://rakazo.com/docs/models.md",
    ),
    ("Spaces", "https://rakazo.com/docs/spaces.md"),
    (
        "Saved credentials and website logins",
        "https://rakazo.com/docs/bot-secrets.md",
    ),
    (
        "Account, preferences, data export, credits, plans, billing",
        "https://rakazo.com/docs/account.md",
    ),
    ("Desktop app", "https://rakazo.com/docs/desktop-app.md"),
    ("Mobile app", "https://rakazo.com/docs/mobile-app.md"),
    (
        "Bots that create and manage bots",
        "https://rakazo.com/docs/fleet-management.md",
    ),
    (
        "Building a plugin",
        "https://rakazo.com/docs/build-a-plugin.md",
    ),
    ("Self-hosting", "https://rakazo.com/docs/self-host.md"),
    (
        "Self-hosted server configuration",
        "https://rakazo.com/docs/self-host-configuration.md",
    ),
    (
        "Release notes, what changed in each version",
        "https://rakazo.com/changelog.md",
    ),
];

/// The built-in skills every user already has (TS
/// `BUILTIN_AGENT_SKILLS` in `builtin-skills.prompt.ts`), minus the
/// ones the user hid (hidden names arrive lowercased).
pub fn builtin_skill_records(hidden_lower: &[String]) -> Vec<SkillMentionRecord> {
    let index = RAKAZO_DOCS
        .iter()
        .map(|(topics, url)| format!("- {topics}: {url}"))
        .collect::<Vec<String>>()
        .join("\n");
    let rakazo_body = format!(
        "Answer questions about Rakazo itself from its docs. Fetch the matching page with web_fetch before answering, then answer briefly in your own words and link the page. If fetching fails or is unavailable, answer only what this index says and link the page. Never invent menus, buttons, or steps the page doesn't show. Account-specific facts (credit balance, plan, usage) aren't in the docs: point to the screen that shows them.\n\n{index}\n\nIn the release notes, entries under Unreleased are not in a release yet, and a self-hosted server may run an older release than the newest one listed.\n\nRakazo is open source; its code is at github.com/elie222/rakazo."
    );
    let entries: [(&str, &str, String); 2] = [
        (
            "Grill Me",
            "Interview me relentlessly about a plan or design until we align.",
            "Interview the user relentlessly about every aspect of their plan or design until you reach a shared understanding. Walk down each branch of the decision tree, resolving dependencies between decisions one by one. For each question, provide your recommended answer.\n\nAsk one question at a time.\n\nIf a question can be answered by exploring the codebase or available context, explore it instead of asking.".to_owned(),
        ),
        (
            "Rakazo",
            "What Rakazo is and how to use it: chat apps, computers, billing, hosting",
            rakazo_body,
        ),
    ];
    entries
        .into_iter()
        .filter(|(name, _, _)| {
            !hidden_lower
                .iter()
                .any(|hidden| hidden == &name.to_lowercase())
        })
        .map(|(name, description, body)| SkillMentionRecord {
            name: name.to_owned(),
            content: build_skill_md(name, description, &body),
        })
        .collect()
}

/// TS `mergeBuiltinSkills`: builtins a user skill of the same name
/// shadows drop out; user skills win.
pub fn merge_builtin_skills(
    builtins: Vec<SkillMentionRecord>,
    user_skills: Vec<SkillMentionRecord>,
) -> Vec<SkillMentionRecord> {
    let mut merged: Vec<SkillMentionRecord> = builtins
        .into_iter()
        .filter(|builtin| find_skill_by_name(&user_skills, &builtin.name).is_none())
        .collect();
    merged.extend(user_skills);
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, content: &str) -> SkillMentionRecord {
        SkillMentionRecord {
            name: name.to_owned(),
            content: content.to_owned(),
        }
    }

    #[test]
    fn forced_slash_expands_with_the_rest_after_it() {
        let skills = vec![skill("Daily standup", "Body of the standup.")];
        let expanded =
            expand_skill_references_in_prompt("/Daily standup\nwrite the update", &skills);
        assert_eq!(
            expanded,
            "Use skill: Daily standup\n\nBody of the standup.\n\nwrite the update"
        );
    }

    #[test]
    fn forced_use_skill_prefix_expands() {
        let skills = vec![skill("Demo", "Demo body.")];
        let expanded = expand_skill_references_in_prompt("Use skill: Demo", &skills);
        assert_eq!(expanded, "Use skill: Demo\n\nDemo body.");
    }

    #[test]
    fn already_expanded_prompts_stay_idempotent() {
        let skills = vec![skill("Demo", "Demo body.")];
        let prompt = "Use skill: Demo\n\nDemo body.\n\nfollow up";
        assert_eq!(expand_skill_references_in_prompt(prompt, &skills), prompt);
        let slashed = "/Demo\nDemo body.";
        assert_eq!(expand_skill_references_in_prompt(slashed, &skills), slashed);
    }

    #[test]
    fn settings_actions_and_unknown_skills_do_not_expand() {
        let skills = vec![skill("Demo", "Demo body.")];
        assert_eq!(
            expand_skill_references_in_prompt("/chat settings open it", &skills),
            "/chat settings open it"
        );
        assert_eq!(
            expand_skill_references_in_prompt("/Missing do it", &skills),
            "/Missing do it"
        );
        assert_eq!(
            expand_skill_references_in_prompt("nothing mentioned", &skills),
            "nothing mentioned"
        );
    }

    #[test]
    fn routine_mentions_expand_and_are_stripped() {
        let skills = vec![
            skill("Daily standup", "Standup body."),
            skill("Demo", "Demo body."),
        ];
        let expanded =
            expand_skill_references_in_prompt("Run the @Daily standup and @Demo now", &skills);
        assert!(
            expanded.contains("Use skill: Daily standup\n\nStandup body."),
            "{expanded}"
        );
        assert!(
            expanded.contains("Use skill: Demo\n\nDemo body."),
            "{expanded}"
        );
        assert!(expanded.contains("Run the and now"), "{expanded}");
        assert!(!expanded.contains('@'), "{expanded}");
    }

    #[test]
    fn a_longer_name_wins_over_its_prefix() {
        let skills = vec![skill("Demo", "Short."), skill("Demo extended", "Long.")];
        let expanded = expand_skill_references_in_prompt("Try @Demo extended please", &skills);
        assert!(
            expanded.contains("Use skill: Demo extended\n\nLong."),
            "{expanded}"
        );
        assert!(!expanded.contains("Short."), "{expanded}");
    }

    #[test]
    fn builtin_records_match_the_ts_bodies() {
        let records = builtin_skill_records(&[]);
        assert_eq!(records.len(), 2);
        assert!(
            records[0].content.starts_with("---\nname: Grill Me\n"),
            "{}",
            records[0].content
        );
        assert!(
            records[0]
                .content
                .contains("Interview the user relentlessly"),
            "{}",
            records[0].content
        );
        assert!(
            records[1]
                .content
                .contains("description: \"What Rakazo is and how to use it: chat apps, computers, billing, hosting\""),
            "{}",
            records[1].content
        );
        let hidden = builtin_skill_records(&["rakazo".to_owned()]);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].name, "Grill Me");
    }

    #[test]
    fn user_skills_shadow_builtins_of_the_same_name() {
        let merged =
            merge_builtin_skills(builtin_skill_records(&[]), vec![skill("Rakazo", "Mine.")]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].content, "Mine.");
    }
}
