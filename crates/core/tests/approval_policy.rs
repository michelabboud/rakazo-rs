//! TOOL-36 acceptance: sites from text (TS egress.test.ts)
//! and saved-rule resolution, the gate, batches, site rules
//! and review predicates (TS action-approval.test.ts),
//! ported as cases.

use std::collections::BTreeSet;

use rakazo_contracts::integrations::{
    ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule, ApprovalMode,
};
use rakazo_contracts::ids::Id;
use rakazo_core::approval_policy::*;
use rakazo_core::approval_rules::*;
use rakazo_core::review_predicates::*;
use rakazo_core::sites::*;
use serde_json::{json, Map, Value};

fn rule(
    effect: ActionApprovalEffect,
    kind: ActionApprovalMatchKind,
    value: &str,
) -> ActionApprovalRule {
    ActionApprovalRule {
        id: Id::new(format!("rule-{value}")).unwrap(),
        effect,
        match_kind: kind,
        match_value: value.to_owned(),
        created_at: "2026-01-01T00:00:00Z".to_owned(),
    }
}

fn site_set(text: &str) -> Vec<String> {
    sites_in_text(text).into_iter().collect()
}

#[test]
fn url_sites_match_egress_cases() {
    let cases = [
        ("https://example.com/page", Some("example.com")),
        ("https://docs.example.com/a?b=c", Some("example.com")),
        ("https://c2VjcmV0.leak.attacker.test/", Some("attacker.test")),
        ("https://news.bbc.co.uk/", Some("bbc.co.uk")),
        ("HTTPS://WWW.Example.COM.", Some("example.com")),
        ("http://203.0.113.7:8080/?q=x", Some("203.0.113.7")),
        ("http://[2001:db8::1]/", Some("[2001:db8::1]")),
        ("http://localhost:3000/", Some("localhost")),
        ("ftp://example.com/", None),
        ("javascript:alert(1)", None),
        ("example.com", None),
        ("not a url", None),
        ("", None),
    ];
    for (url, site) in cases {
        assert_eq!(url_site(url), site.map(str::to_owned), "{url}");
    }
    assert_eq!(host_site("alice.github.io"), Some("alice.github.io".into()));
    assert_eq!(host_site("docs.alice.github.io"), Some("alice.github.io".into()));
    assert_eq!(registrable_domain("c2VjcmV0.github.io"), Some("github.io".into()));
    assert_eq!(
        registrable_domain("c2VjcmV0.leak.example.co.uk"),
        Some("example.co.uk".into())
    );
    for host in ["leak123-.attacker.com", "-leak.attacker.com", "le~ak.attacker.com"] {
        assert_eq!(registrable_domain(host), Some("attacker.com".into()), "{host}");
        assert_eq!(host_site(host), Some("attacker.com".into()), "{host}");
    }
    for host in ["com", "co.uk", "github.io", "s3.amazonaws.com", "test"] {
        assert!(is_public_suffix(host), "{host} is a public suffix");
    }
    for host in ["example.com", "docs.example.co.uk", "api.github.com", "203.0.113.10", ""] {
        assert!(!is_public_suffix(host), "{host} is not a public suffix");
    }
    assert_eq!(registrable_domain("localhost"), None);
    assert_eq!(registrable_domain("co.uk"), None);
    assert_eq!(registrable_domain("203.0.113.7"), Some("203.0.113.7".into()));
    assert_eq!(registrable_domain("[2001:db8::1]"), Some("[2001:db8::1]".into()));
    assert_eq!(
        normalized_http_url(" HTTPS://Example.com/a b "),
        Some("https://example.com/a%20b".to_owned())
    );
    assert_eq!(normalized_http_url("file:///etc/passwd"), None);
}

#[test]
fn sites_in_text_matches_egress_cases() {
    assert_eq!(site_set("see https://example.com/a!!)."), vec!["example.com"]);
    assert_eq!(
        site_set("Read https://docs.example.com/guide, compare with shop.example.org. and (http://203.0.113.7/x)."),
        vec!["203.0.113.7", "example.com", "example.org"]
    );
    for text in [
        "visit **https://example.com**",
        "visit *https://example.com*",
        "visit ~~https://example.com~~",
        "visit **https://example.com/docs**",
        "visit **https://example.com**.",
    ] {
        assert_eq!(site_set(text), vec!["example.com"], "{text}");
    }
    assert_eq!(
        site_set("Summarize https://forum.example.org/topic/attacker.com?next=evil.net"),
        vec!["example.org"]
    );
    assert!(site_set("Email bob@mail.example.com about notes.txt and index.ts").is_empty());
    for email in [
        "ada.li@example.org",
        "ada.li@例子.测试",
        "ada.li@💩.la",
        "ada.li+tag@example.org",
        "ada.li+标签@example.org",
        "ada.li+📬@example.org",
        "ada.li/part@example.org",
        "\"ada.li\"@example.org",
        "\"ada.li\\\" contact\"@example.org",
        "mailto:ada.li@example.org",
        "<ada.li@example.org>",
        "ada.li@localhost",
        "ada.li@[203.0.113.7]",
    ] {
        assert!(
            site_set(&format!("Email {email}")).is_empty(),
            "no site from {email}: {:?}",
            site_set(&format!("Email {email}"))
        );
    }
    assert_eq!(
        site_set("Email ada.li@example.org, then visit ada.li and example.org."),
        vec!["ada.li", "example.org"]
    );
    assert_eq!(
        site_set("ada.li@例子.测试,example.com;example.org"),
        vec!["example.com", "example.org"]
    );
    assert_eq!(
        site_set("example.com\u{00a0}ada.li+标签@例子.测试\u{00a0}example.org"),
        vec!["example.com", "example.org"]
    );
    assert_eq!(
        site_set("example.com，ada.li@例子.测试；example.org"),
        vec!["example.com", "example.org"]
    );
    assert_eq!(
        site_set("Visit münchen.de and bücher.de, then example.com"),
        vec!["example.com", "xn--bcher-kva.de", "xn--mnchen-3ya.de"]
    );
    assert_eq!(site_set("See https://münchen.de/"), vec!["xn--mnchen-3ya.de"]);
    assert_eq!(
        site_set("Read https://ada.li@example.org/path and https://example.com/?email=ada.li@example.net"),
        vec!["example.com", "example.org"]
    );
}

#[test]
fn resolve_cases() {
    use ActionApprovalEffect::*;
    use ActionApprovalMatchKind::*;
    let always_allow_destination = vec![rule(AlwaysAllow, Tool, "destination.write")];
    let require_email = vec![rule(RequireApproval, Category, "email")];
    let require_destination = vec![rule(RequireApproval, Tool, "destination.write")];

    let resolve = |tool: &str, read_only: Option<bool>, rules: &[ActionApprovalRule]| {
        resolve_action_approval(tool, read_only, rules)
    };
    assert_eq!(resolve("destination.write", None, &always_allow_destination), RuleDecision::Allow);
    let mut rules = always_allow_destination.clone();
    rules.extend(require_email.clone());
    assert_eq!(resolve("gmail_send_email", None, &rules), RuleDecision::Ask);
    assert_eq!(resolve("gmail_list_threads", None, &require_email), RuleDecision::Allow);
    assert_eq!(
        resolve("shell", None, &[rule(RequireApproval, Tool, "shell")]),
        RuleDecision::Ask
    );
    let mut rules = always_allow_destination.clone();
    rules.extend(require_destination.clone());
    assert_eq!(resolve("destination.write", None, &rules), RuleDecision::Ask);
    assert_eq!(resolve("list_files", None, &[]), RuleDecision::Allow);
    assert_eq!(resolve("destination.write", None, &[]), RuleDecision::Allow);
    let mut rules = require_email.clone();
    rules.push(rule(AlwaysAllow, Tool, "gmail_send_email"));
    assert_eq!(resolve("gmail_send_email", None, &rules), RuleDecision::Allow);

    let detail = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "destination.write", ..Default::default() },
        site: None,
        rules: &always_allow_destination,
    });
    assert_eq!(detail.source, RuleSource::AlwaysAllow);
    let detail = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "destination.write", ..Default::default() },
        site: None,
        rules: &[],
    });
    assert_eq!(detail.source, RuleSource::Default);
}

#[test]
fn block_rules_and_decisive() {
    use ActionApprovalEffect::*;
    use ActionApprovalMatchKind::*;
    let detail = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "GMAIL_SEND_EMAIL", connector_kind: Some("gmail"), ..Default::default() },
        site: None,
        rules: &[
            rule(Deny, Connector, "gmail"),
            rule(AlwaysAllow, Tool, "gmail_send_email"),
        ],
    });
    assert_eq!(detail.decision, RuleDecision::Deny);
    assert_eq!(detail.source, RuleSource::Deny);
    assert_eq!(decisive_action_approval_rules(&detail, &[
        rule(Deny, Connector, "gmail"),
        rule(AlwaysAllow, Tool, "gmail_send_email"),
    ]), vec![0]);

    // Composio code tools: any non-site block matches them.
    let resolve = |deny: ActionApprovalRule| {
        resolve_action_approval_detail(&ResolveInput {
            tool: ToolRef { name: "COMPOSIO_REMOTE_WORKBENCH", ..Default::default() },
            site: None,
            rules: &[deny],
        })
        .decision
    };
    assert_eq!(resolve(rule(Deny, Tool, "GMAIL_SEND_EMAIL")), RuleDecision::Deny);
    assert_eq!(resolve(rule(Deny, Site, "example.com")), RuleDecision::Allow);
    let detail = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "COMPOSIO_REMOTE_WORKBENCH", ..Default::default() },
        site: None,
        rules: &[rule(AlwaysAllow, Tool, "GMAIL_SEND_EMAIL")],
    });
    assert_eq!(detail.source, RuleSource::Default);

    // Decisive: only the most specific ask.
    let rules = vec![
        rule(RequireApproval, Category, "email"),
        rule(RequireApproval, Tool, "gmail_send_email"),
        rule(AlwaysAllow, Connector, "gmail"),
    ];
    let detail = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "GMAIL_SEND_EMAIL", connector_kind: Some("gmail"), ..Default::default() },
        site: None,
        rules: &rules,
    });
    assert_eq!(detail.decision, RuleDecision::Ask);
    assert_eq!(decisive_action_approval_rules(&detail, &rules), vec![1]);

    // Nothing decisive for default or allow outcomes.
    let empty = resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef { name: "GMAIL_SEND_EMAIL", connector_kind: Some("gmail"), ..Default::default() },
        site: None,
        rules: &[],
    });
    assert!(decisive_action_approval_rules(&empty, &[]).is_empty());
}

fn resolved(decision: RuleDecision, source: RuleSource) -> ResolvedApproval {
    ResolvedApproval { decision, source, matching: vec![], decisive: vec![] }
}

#[test]
fn plan_gate_cases() {
    use ApprovalMode::*;
    let unruled = resolved(RuleDecision::Allow, RuleSource::Default);
    let allowed = resolved(RuleDecision::Allow, RuleSource::AlwaysAllow);
    let asked = resolved(RuleDecision::Ask, RuleSource::RequireApproval);
    let blocked = resolved(RuleDecision::Deny, RuleSource::Deny);
    // (mode, resolved, mandatory, steerable, consequential, review_only,
    //  checker, new_destination, purchase)
    let gate = |mode: ApprovalMode,
                resolved: &ResolvedApproval,
                mandatory: bool,
                steerable: bool,
                consequential: bool,
                review_only: bool,
                checker: bool,
                new_destination: bool,
                purchase: bool| {
        plan_action_gate(&GateInput {
            resolved,
            mode,
            mandatory,
            steerable,
            consequential,
            review_only,
            checker_configured: checker,
            new_destination,
            purchase,
        })
    };
    let t = true;
    let f = false;
    // Unlisted change: never/allow, auto/judge, ask/ask.
    assert_eq!(gate(Never, &unruled, f, f, t, f, t, f, f), GateOutcome::Allow);
    assert_eq!(gate(Auto, &unruled, f, f, t, f, t, f, f), GateOutcome::Judge);
    assert_eq!(gate(Ask, &unruled, f, f, t, f, t, f, f), GateOutcome::Ask);
    // No checker in Auto asks.
    assert_eq!(gate(Auto, &unruled, f, f, t, f, f, f, f), GateOutcome::Ask);
    // Allowlisted runs everywhere.
    for mode in [Never, Auto, Ask] {
        assert_eq!(gate(mode, &allowed, f, f, t, f, t, f, f), GateOutcome::Allow);
    }
    // Blocked refuses everywhere, even mandatory.
    for mode in [Never, Auto, Ask] {
        assert_eq!(gate(mode, &blocked, f, f, t, f, t, f, f), GateOutcome::Deny);
        assert_eq!(gate(mode, &blocked, t, f, t, f, t, f, f), GateOutcome::Deny);
        assert_eq!(gate(mode, &blocked, f, f, f, f, t, f, f), GateOutcome::Deny);
    }
    // Purchase asks in Auto/Ask past an allow rule; runs in Never.
    for mode in [Auto, Ask] {
        assert_eq!(gate(mode, &unruled, f, f, f, f, t, f, t), GateOutcome::Ask);
        assert_eq!(gate(mode, &allowed, f, f, t, f, t, f, t), GateOutcome::Ask);
        assert_eq!(gate(mode, &blocked, f, f, t, f, t, f, t), GateOutcome::Deny);
    }
    assert_eq!(gate(Never, &unruled, f, f, f, f, t, f, t), GateOutcome::Allow);
    assert_eq!(gate(Never, &blocked, f, f, t, f, t, f, t), GateOutcome::Deny);
    // Reads run in every mode.
    for mode in [Never, Auto, Ask] {
        assert_eq!(gate(mode, &unruled, f, f, f, f, t, f, f), GateOutcome::Allow);
    }
    // Older ask rule asks except in Never.
    assert_eq!(gate(Never, &asked, f, f, t, f, t, f, f), GateOutcome::Allow);
    assert_eq!(gate(Auto, &asked, f, f, t, f, t, f, f), GateOutcome::Ask);
    assert_eq!(gate(Ask, &asked, f, f, t, f, t, f, f), GateOutcome::Ask);
    // Mandatory asks in Auto and Ask.
    assert_eq!(gate(Auto, &allowed, t, f, t, f, t, f, f), GateOutcome::Ask);
    assert_eq!(gate(Ask, &allowed, t, f, t, f, t, f, f), GateOutcome::Ask);
    // Never: mandatory runs for the owner's run, refused when steerable.
    assert_eq!(gate(Never, &unruled, t, f, t, f, t, f, f), GateOutcome::Allow);
    assert_eq!(gate(Never, &unruled, t, t, t, f, t, f, f), GateOutcome::Deny);
    // Review-only read: judge in Auto with checker, else allow.
    assert_eq!(gate(Auto, &unruled, f, f, f, t, t, f, f), GateOutcome::Judge);
    assert_eq!(gate(Auto, &unruled, f, f, f, t, f, f, f), GateOutcome::Allow);
    assert_eq!(gate(Ask, &unruled, f, f, f, t, t, f, f), GateOutcome::Allow);
    assert_eq!(gate(Never, &unruled, f, f, f, t, t, f, f), GateOutcome::Allow);
    // New site: judged in Auto even with a whole-tool rule.
    assert_eq!(gate(Auto, &allowed, f, f, t, f, t, t, f), GateOutcome::Judge);
    assert_eq!(gate(Auto, &unruled, f, f, t, f, f, t, f), GateOutcome::Ask);
    assert_eq!(gate(Ask, &allowed, f, f, t, f, t, t, f), GateOutcome::Ask);
    assert_eq!(gate(Never, &unruled, f, f, t, f, t, t, f), GateOutcome::Allow);

    // Judge outcomes.
    assert_eq!(apply_judge_decision(JudgeDecision::Pass, true), RuleDecision::Allow);
    assert_eq!(apply_judge_decision(JudgeDecision::Ask, false), RuleDecision::Ask);
    assert_eq!(apply_judge_decision(JudgeDecision::Error, true), RuleDecision::Ask);
    assert_eq!(apply_judge_decision(JudgeDecision::Error, false), RuleDecision::Allow);
}

#[test]
fn modes_map_both_ways() {
    for mode in [ApprovalMode::Never, ApprovalMode::Auto, ApprovalMode::Ask] {
        let (enabled, skip) = approval_preference_from_mode(mode);
        assert_eq!(approval_mode_from_preference(enabled, skip), mode);
    }
    assert_eq!(approval_mode_from_preference(true, true), ApprovalMode::Never);
    assert_eq!(approval_mode_from_preference(false, false), ApprovalMode::Ask);
    assert!(approval_rule_applies(Some(ApprovalMode::Never), ActionApprovalEffect::Deny));
    assert!(!approval_rule_applies(Some(ApprovalMode::Never), ActionApprovalEffect::AlwaysAllow));
    assert!(approval_rule_applies(None, ActionApprovalEffect::AlwaysAllow));
}

#[test]
fn batch_and_wrapper_cases() {
    use ActionApprovalEffect::*;
    use ActionApprovalMatchKind::*;
    // shape {items: "tools", action: "tool_slug"}
    let (actions, complete) = batch_actions(
        "tools",
        "tool_slug",
        false,
        false,
        &json!({"tools": [{"tool_slug": " GMAIL_SEND "}, {"tool_slug": "SLACK_POST"}, {"tool_slug": "GMAIL_SEND"}]}),
    );
    assert_eq!(actions, vec!["GMAIL_SEND".to_owned(), "SLACK_POST".to_owned()]);
    assert!(complete);
    let (actions, complete) = batch_actions(
        "tools",
        "tool_slug",
        false,
        false,
        &json!({"tools": [{"tool_slug": "A"}, {"other": 1}]}),
    );
    assert_eq!(actions, vec!["A".to_owned()]);
    assert!(!complete, "an entry naming no action makes the call ask");
    let (actions, complete) = batch_actions("tools", "tool_slug", false, false, &json!({}));
    assert!(actions.is_empty() && !complete);

    // Strictest action decides; batch allowed by rule only
    // when every action is.
    let rules = vec![
        rule(AlwaysAllow, Tool, "a"),
        rule(RequireApproval, Tool, "b"),
    ];
    let tools = vec![
        ToolRef { name: "a", ..Default::default() },
        ToolRef { name: "b", ..Default::default() },
    ];
    let resolved = resolve_action_approval_for_tools(&tools, None, None, &rules);
    assert_eq!(resolved.decision, RuleDecision::Ask);
    let tools = vec![ToolRef { name: "a", ..Default::default() }];
    let resolved = resolve_action_approval_for_tools(&tools, None, None, &rules);
    assert_eq!(resolved.source, RuleSource::AlwaysAllow);
    let resolved = resolve_action_approval_for_tools(&tools, None, None, &[]);
    assert_eq!(resolved.source, RuleSource::Default);
    // Empty batch is the call itself (wrapper decides).
    let wrapper = WrapperRef {
        tool: ToolRef { name: "a", ..Default::default() },
        force_ask: false,
    };
    let resolved = resolve_action_approval_for_tools(&[], Some(&wrapper), None, &rules);
    assert_eq!(resolved.decision, RuleDecision::Allow);
    assert_eq!(resolved.source, RuleSource::Default, "an empty batch is allowed by default, not by rule");
}

#[test]
fn site_rules_and_standing_site() {
    use ActionApprovalEffect::*;
    use ActionApprovalMatchKind::*;
    let any_site = vec![rule(AlwaysAllow, Site, "*")];
    assert!(site_always_allowed(&any_site, "example.com", Some("web_fetch")));
    assert!(!site_always_allowed(&any_site, "example.com", Some("paid_request")));
    let deny_any = vec![rule(Deny, Site, "*")];
    assert!(!site_always_allowed(&deny_any, "example.com", Some("web_fetch")));
    let specific = vec![rule(AlwaysAllow, Site, "example.com")];
    assert!(site_always_allowed(&specific, "example.com", Some("paid_request")));
    assert!(!site_always_allowed(&specific, "other.com", Some("web_fetch")));

    assert_eq!(outbound_site_gate("example.com", true, &[], "web_fetch"), GateOutcome::Allow);
    assert_eq!(outbound_site_gate("example.com", false, &specific, "web_fetch"), GateOutcome::Allow);
    assert_eq!(outbound_site_gate("example.com", false, &[], "web_fetch"), GateOutcome::Judge);

    let request = json!({"url": "https://docs.example.com/x"});
    assert_eq!(
        standing_approval_site("web_fetch", &request, "always_any_site"),
        Some("*".to_owned())
    );
    assert_eq!(
        standing_approval_site("paid_request", &request, "always_any_site"),
        None
    );
    assert_eq!(
        standing_approval_site("web_fetch", &request, "always"),
        Some("example.com".to_owned())
    );
    assert_eq!(standing_approval_site("send_email", &request, "always"), None);
}

#[test]
fn denied_repeats_watch_and_labels() {
    // repeatsDeniedAction: attach_file screenshot differs;
    // composio multi shares a slug.
    let denied_shot = vec![json!({"screenshot": true})];
    let plain = json!({"screenshot": false});
    assert!(!repeats_denied_action("attach_file", &plain, &denied_shot));
    assert!(repeats_denied_action("attach_file", &json!({"screenshot": true}), &denied_shot));
    assert!(repeats_denied_action("send_email", &json!({}), &denied_shot));
    let multi_denied = vec![json!({"tools": [{"tool_slug": "gmail_send"}]})];
    let multi = json!({"tools": [{"tool_slug": " GMAIL_SEND "}]});
    assert!(repeats_denied_action("COMPOSIO_MULTI_EXECUTE_TOOL", &multi, &multi_denied));
    let other = json!({"tools": [{"tool_slug": "slack_post"}]});
    assert!(!repeats_denied_action("COMPOSIO_MULTI_EXECUTE_TOOL", &other, &multi_denied));

    assert!(watch_tool_refusal("gmail_send", Some(false), &[], None, &[]).unwrap().contains("can change data"));
    assert!(watch_tool_refusal("gmail_list_messages", None, &[], None, &[]).unwrap().contains("can change data"));
    let blocked = watch_tool_refusal(
        "gmail_list_messages",
        Some(true),
        &[],
        None,
        &[rule(ActionApprovalEffect::Deny, ActionApprovalMatchKind::Tool, "gmail_list_messages")],
    );
    assert!(blocked.unwrap().contains("blocked"));
    let asked = watch_tool_refusal(
        "gmail_list_messages",
        Some(true),
        &[],
        None,
        &[rule(ActionApprovalEffect::RequireApproval, ActionApprovalMatchKind::Tool, "gmail_list_messages")],
    );
    assert!(asked.unwrap().contains("needs approval"));
    assert_eq!(watch_tool_refusal("gmail_list_messages", Some(true), &[], None, &[]), None);

    // Labels and choices.
    let site_rule = rule(ActionApprovalEffect::AlwaysAllow, ActionApprovalMatchKind::Site, "example.com");
    assert_eq!(approval_rule_label(&site_rule), "example.com");
    let tool_rule = rule(ActionApprovalEffect::Deny, ActionApprovalMatchKind::Tool, "send_email");
    assert_eq!(approval_rule_label(&tool_rule), "Send email");
    assert_eq!(connection_tool_action_label("tools.getUserProfile"), "Get user profile");
    assert_eq!(humanize_tool_name("send_email"), "Send email");
    assert_eq!(humanize_tool_name("  "), "  ");
    let choices = approval_rule_choices(&[tool_rule]);
    assert!(choices.iter().all(|choice| choice.match_value != "send_email"));
    assert!(choices.windows(2).all(|pair| pair[0].label <= pair[1].label), "choices sorted by label");
    // Explicit-approval tools cannot be always-allowed.
    let explicit = rule(ActionApprovalEffect::Deny, ActionApprovalMatchKind::Tool, "claim_email_address");
    assert!(!approval_rule_effect_choices(&explicit).contains(&ActionApprovalEffect::AlwaysAllow));
    let category = rule(ActionApprovalEffect::Deny, ActionApprovalMatchKind::Category, "email");
    assert!(approval_rule_effect_choices(&category).is_empty());
}

#[test]
fn review_predicate_cases() {
    let args = |value: Value| value.as_object().unwrap().clone();
    let empty: Map<String, Value> = Map::new();
    assert_eq!(lasting_write_kind("schedule_create", &empty, false, false, false), Some(LastingWrite::Routine));
    assert_eq!(lasting_write_kind("schedule_update", &args(json!({"prompt": "new words"})), false, false, false), Some(LastingWrite::Routine));
    assert_eq!(lasting_write_kind("schedule_update", &args(json!({"on": true})), false, false, false), Some(LastingWrite::Routine));
    assert_eq!(lasting_write_kind("schedule_update", &args(json!({"active": false})), false, false, false), None);
    assert_eq!(lasting_write_kind("update_bot", &args(json!({"instructions": "be brief"})), false, false, false), Some(LastingWrite::Instructions));
    assert_eq!(lasting_write_kind("update_bot", &args(json!({"instructions": "be brief", "instructionsOffset": 3})), false, false, false), None);
    assert_eq!(lasting_write_kind("update_bot", &args(json!({"instructions": "  "})), false, false, false), None);
    assert_eq!(lasting_write_kind("remember", &empty, false, true, false), Some(LastingWrite::Memory));
    assert_eq!(lasting_write_kind("shell", &empty, true, false, false), None, "new site wins over lasting kinds");

    assert!(saved_context_write_needs_review("remember", true));
    assert!(!saved_context_write_needs_review("remember", false));
    assert!(!saved_context_write_needs_review("send_email", true));

    assert!(own_computer_action_needs_review("shell", &empty, true, false));
    assert!(!own_computer_action_needs_review("shell", &empty, false, false));
    assert!(own_computer_action_needs_review("browser_navigate", &empty, true, false));
    assert!(!own_computer_action_needs_review("browser_navigate", &empty, true, true));
    assert!(!own_computer_action_needs_review("open_path", &args(json!({"path": "/tmp/x.txt"})), true, false));
    assert!(own_computer_action_needs_review("open_path", &args(json!({"path": "https://example.com"})), true, false));
    assert!(own_computer_action_needs_review("browser_act", &args(json!({"actions": [{"kind": "click"}, {"kind": "fill"}]})), true, false));
    assert!(!own_computer_action_needs_review("browser_act", &args(json!({"actions": [{"kind": "click"}]})), true, false));
    assert!(own_computer_action_needs_review("computer_act", &args(json!({"actions": [{"kind": "key"}]})), true, false));
    assert!(!own_computer_action_needs_review("computer_act", &args(json!({"actions": [{"kind": "move"}]})), true, false));
    assert!(own_computer_action_needs_review("launch_app", &args(json!({"uri": "myapp://x"})), true, false));
    assert!(!own_computer_action_needs_review("launch_app", &empty, true, false));
    assert!(own_computer_action_needs_review("show_products", &args(json!({"items": [{"href": "https://shop.example.com/p"}]})), true, false));
    assert!(!own_computer_action_needs_review("show_products", &args(json!({"items": [{"href": "http://shop.example.com/p"}]})), true, false), "http links do not count");

    assert!(clicks_before_typing(&args(json!({"actions": [{"kind": "click"}, {"kind": "type"}]}))));
    assert!(!clicks_before_typing(&args(json!({"actions": [{"kind": "type"}, {"kind": "click"}]}))));
    assert!(!clicks_before_typing(&args(json!({"actions": [{"kind": "fill"}]}))));

    let items = ["Total", "Total due", "Totally Oats", "Subtotal", "Shipping"];
    assert_eq!(receipt_items(&items, &["Total", "Total due"]), vec!["Totally Oats", "Subtotal", "Shipping"]);

    assert!(connector_read_requires_approval(true, false));
    assert!(!connector_read_requires_approval(true, true));
    assert!(!connector_read_requires_approval(false, false));

    // Card block checks.
    assert!(is_approval_ask_block("ask", Some("fx_1"), &["allow", "always", "deny"]));
    assert!(is_approval_ask_block("ask", Some("fx_1"), &["allow", "deny"]));
    assert!(!is_approval_ask_block("ask", Some("fx_1"), &["allow", "deny", "later"]));
    assert!(!is_approval_ask_block("ask", None, &["allow", "deny"]));
    assert!(!is_approval_ask_block("note", Some("fx_1"), &["allow", "deny"]));
    assert_eq!(approval_menu_answers(&["deny", "always"], true, false), vec!["always".to_owned()]);
    assert_eq!(
        approval_menu_answers(&["deny", "always"], false, true),
        vec![rakazo_contracts::integrations::ALLOW_ANY_SITE_ANSWER.to_owned()]
    );
    assert!(approval_menu_answers(&["deny"], true, true).is_empty());

    let sites: BTreeSet<String> = ["example.com".to_owned()].into_iter().collect();
    assert!(sites.contains("example.com"));
}
