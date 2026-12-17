//! Hidden prompts for bot creation and app connection (ACC-8 G2/G3, A9).
//! TS source: apps/api/src/bots/hidden-turns.prompt.ts.

/// TS `BotIntroSignupSurvey`: the signup answers an intro may quote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotIntroSignupSurvey {
    pub use_: Option<String>,
    pub team_size: Option<String>,
    pub reason: Option<String>,
}

/// TS `SIGNUP_REASON_PROMPT_MAX`.
const SIGNUP_REASON_PROMPT_MAX: usize = 300;

/// The first `units` UTF-16 units of `value` (JS `slice(0, units)`);
/// a lone surrogate at the cut becomes U+FFFD.
fn slice_utf16_units(value: &str, units: usize) -> String {
    let taken: Vec<u16> = value.encode_utf16().take(units).collect();
    String::from_utf16_lossy(&taken)
}

fn format_signup_survey_context(survey: Option<&BotIntroSignupSurvey>) -> Vec<String> {
    let Some(survey) = survey else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let team = survey.team_size.as_deref().map(str::trim);
    let team_suffix = match team {
        Some(team) if !team.is_empty() => format!(" (team of {team})"),
        _ => String::new(),
    };
    match survey.use_.as_deref() {
        Some("personal") => lines.push("They signed up for personal use.".to_owned()),
        Some("work") => {
            lines.push(format!("They signed up for work{team_suffix}."));
        }
        Some("both") => {
            lines.push(format!(
                "They signed up for personal and work use{team_suffix}."
            ));
        }
        _ => {}
    }
    let reason = survey
        .reason
        .as_deref()
        .map(|text| slice_utf16_units(text.trim(), SIGNUP_REASON_PROMPT_MAX));
    if let Some(reason) = reason.filter(|text| !text.is_empty()) {
        lines.push(format!(
            "They said they signed up to: {}.",
            serde_json::to_string(&reason).unwrap_or_else(|_| "\"\"".to_owned())
        ));
    }
    lines
}

/// G2 (TS `botIntroPrompt`): the creation intro's hidden prompt,
/// word for word. `user_name` is the display name (empty for none);
/// `space_name` is set only for a non-default space.
pub fn bot_intro_prompt(
    user_name: &str,
    space_name: Option<&str>,
    disabled_builtin_tools: &[String],
    signup_survey: Option<&BotIntroSignupSurvey>,
) -> String {
    let can_ask = !disabled_builtin_tools.iter().any(|tool| tool == "ask_user");
    let can_update = !disabled_builtin_tools
        .iter()
        .any(|tool| tool == "update_bot");
    let by_name = if user_name.is_empty() {
        ""
    } else {
        " by first name"
    };
    let survey_lines = format_signup_survey_context(signup_survey);
    let has_reason = signup_survey
        .and_then(|survey| survey.reason.as_deref())
        .is_some_and(|reason| !reason.trim().is_empty());
    let options = "two to four short, concrete task options grounded in what you know about them and anything your profile already says — avoid vague slogans or stock lists";
    let mut first_line = vec!["You were just created.".to_owned()];
    if !user_name.is_empty() {
        first_line.push(format!("{user_name} made you."));
    }
    if let Some(space_name) = space_name {
        first_line.push(format!("Their team space is called \"{space_name}\"."));
    }
    first_line.extend(survey_lines);
    let mut parts: Vec<String> = vec![first_line.join(" ")];
    if can_ask {
        parts.push(format!(
            "Call ask_user right away, with no text before it. Its question greets them{by_name} in a few words and asks what they want you for (or, if your profile already makes that clear, what to tackle first), with {options}. They can also type their own answer."
        ));
    } else {
        parts.push(format!(
            "Greet them{by_name} in a few words and ask in one sentence what they want you for (or, if your profile already makes that clear, what to tackle first), suggesting {options}."
        ));
    }
    if has_reason {
        parts.push(
            "Build directly on what they said they signed up for instead of asking from scratch."
                .to_owned(),
        );
    }
    if can_update {
        parts.push(
            "Once you know what you are for, use update_bot to set what is already clear: a one-line description of what you do, your instructions on how you do it, and a short name if yours is still a placeholder like \"New Bot\". Leave anything vague unset to fill in later as the work becomes clearer, and otherwise keep your name and look."
                .to_owned(),
        );
    }
    parts.push(
        "Wait for their reply before starting work — then get started, asking one follow-up only if you cannot start without it."
            .to_owned(),
    );
    parts.join("\n")
}

/// A9 (TS `appConnectedPrompt`): the follow-up's hidden prompt.
pub fn app_connected_prompt(name: &str) -> String {
    let quoted = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "The user just connected {quoted} from the chat card. Continue any unfinished work that was waiting for this app. If none remains, briefly confirm the connection."
    )
}

/// TS `mcpConnectedPrompt` (same file; the MCP card flow uses it).
pub fn mcp_connected_prompt(name: &str) -> String {
    let quoted = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "The user just connected the MCP server {quoted} from its approval card, so its tools are available now. Carry on with what they asked for. If nothing is left to do, confirm in one short sentence."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn survey(use_: &str, team_size: &str, reason: &str) -> BotIntroSignupSurvey {
        BotIntroSignupSurvey {
            use_: Some(use_.to_owned()),
            team_size: Some(team_size.to_owned()),
            reason: Some(reason.to_owned()),
        }
    }

    #[test]
    fn intro_plain() {
        let prompt = bot_intro_prompt("Ada", None, &[], None);
        let expected = concat!(
            "You were just created. Ada made you.\n",
            "Call ask_user right away, with no text before it. Its question greets them by first name in a few words and asks what they want you for (or, if your profile already makes that clear, what to tackle first), with two to four short, concrete task options grounded in what you know about them and anything your profile already says — avoid vague slogans or stock lists. They can also type their own answer.\n",
            "Once you know what you are for, use update_bot to set what is already clear: a one-line description of what you do, your instructions on how you do it, and a short name if yours is still a placeholder like \"New Bot\". Leave anything vague unset to fill in later as the work becomes clearer, and otherwise keep your name and look.\n",
            "Wait for their reply before starting work — then get started, asking one follow-up only if you cannot start without it."
        );
        assert_eq!(prompt, expected);
    }

    #[test]
    fn intro_no_name_no_tools_team_space() {
        let disabled = vec!["ask_user".to_owned(), "update_bot".to_owned()];
        let prompt = bot_intro_prompt("", Some("Acme"), &disabled, None);
        let expected = concat!(
            "You were just created. Their team space is called \"Acme\".\n",
            "Greet them in a few words and ask in one sentence what they want you for (or, if your profile already makes that clear, what to tackle first), suggesting two to four short, concrete task options grounded in what you know about them and anything your profile already says — avoid vague slogans or stock lists.\n",
            "Wait for their reply before starting work — then get started, asking one follow-up only if you cannot start without it."
        );
        assert_eq!(prompt, expected);
    }

    #[test]
    fn intro_survey_lines() {
        let prompt = bot_intro_prompt("Ada", None, &[], Some(&survey("work", "5", "ship faster")));
        assert!(prompt.starts_with(
            "You were just created. Ada made you. They signed up for work (team of 5). They said they signed up to: \"ship faster\".\n"
        ));
        assert!(prompt.contains(
            "Build directly on what they said they signed up for instead of asking from scratch.\n"
        ));
        let personal = bot_intro_prompt("", None, &[], Some(&survey("personal", "9", "")));
        assert!(personal.contains("They signed up for personal use."));
        assert!(!personal.contains("(team of 9)"));
        assert!(!personal.contains("Build directly"));
        let both = bot_intro_prompt("", None, &[], Some(&survey("both", "", "x")));
        assert!(both.contains("They signed up for personal and work use."));
        let other = bot_intro_prompt("", None, &[], Some(&survey("school", "3", "")));
        assert!(!other.contains("They signed up"));
    }

    #[test]
    fn intro_reason_cut_at_300_units() {
        let reason = "r".repeat(400);
        let prompt = bot_intro_prompt("", None, &[], Some(&survey("personal", "", &reason)));
        assert!(prompt.contains(&format!("\"{}\"", "r".repeat(300))));
        assert!(!prompt.contains(&"r".repeat(301)));
    }

    #[test]
    fn connected_prompts() {
        assert_eq!(
            app_connected_prompt("Slack"),
            "The user just connected \"Slack\" from the chat card. Continue any unfinished work that was waiting for this app. If none remains, briefly confirm the connection."
        );
        assert_eq!(
            mcp_connected_prompt("GitHub"),
            "The user just connected the MCP server \"GitHub\" from its approval card, so its tools are available now. Carry on with what they asked for. If nothing is left to do, confirm in one short sentence."
        );
    }
}
