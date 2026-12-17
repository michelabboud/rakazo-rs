//! Inline app-connection cards and catalog matching (ACC-8 K1-K3).
//! TS source: packages/core/src/integrations/app-connect.ts,
//! featured-connectors.ts, primitives/slice-well-formed.ts, and the
//! preset rows of mcp-source-presets.ts (id, name, url, noAuth only —
//! the fields `mcpPresetForBlock` and the connected check read).

use rakazo_contracts::integrations::ConnectionCatalogItem;
use rakazo_contracts::threads_message_blocks::{AppConnectStatus, MessageBlock};
use serde_json::Value;

/// Synthetic connector id for inline `app_connect` cards backed by a
/// built-in MCP preset (TS `MCP_PRESET_CONNECTOR_ID`).
pub const MCP_PRESET_CONNECTOR_ID: &str = "mcp_preset";

/// Curated card descriptions (TS `APP_DESCRIPTIONS`).
const APP_DESCRIPTIONS: &[(&str, &str)] = &[
    ("slack", "Search, read, and send messages."),
    ("gmail", "Search, read, draft, and send email."),
    ("googlecalendar", "Search events and schedule meetings."),
    ("notion", "Search and edit pages and databases."),
    ("googledocs", "Draft and edit documents."),
    ("hackernews", "Search stories and discussions."),
];

/// Featured connector ids (TS `FEATURED_CONNECTOR_IDS`).
pub const FEATURED_CONNECTOR_IDS: &[&str] = &[
    "gmail",
    "google-calendar",
    "google-drive",
    "slack",
    "notion",
];

/// Featured aliases (TS `FEATURED_ALIASES`), parallel to
/// [`FEATURED_CONNECTOR_IDS`].
const FEATURED_ALIASES: &[&[&str]] = &[
    &["gmail", "googlemail", "google mail"],
    &[
        "googlecalendar",
        "google calendar",
        "google_calendar",
        "gcal",
    ],
    &["googledrive", "google drive", "google_drive", "gdrive"],
    &["slack", "slackbot"],
    &["notion", "notion.so"],
];

fn normalize_connector_key(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// TS `matchFeaturedConnectorId`.
pub fn match_featured_connector_id(value: &str) -> Option<&'static str> {
    let normalized = normalize_connector_key(value);
    if normalized.is_empty() {
        return None;
    }
    for (index, aliases) in FEATURED_ALIASES.iter().enumerate() {
        if aliases
            .iter()
            .any(|alias| normalize_connector_key(alias) == normalized)
        {
            return Some(FEATURED_CONNECTOR_IDS[index]);
        }
    }
    None
}

/// TS `featuredConnectorProvidersMatch`.
pub fn featured_connectors_match(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    match (
        match_featured_connector_id(left),
        match_featured_connector_id(right),
    ) {
        (Some(left_id), Some(right_id)) => left_id == right_id,
        _ => false,
    }
}

/// TS `sliceWellFormed(value, end)`: `value.slice(0, end)` in UTF-16
/// units, backing off one unit when the cut would split a surrogate pair.
pub fn slice_well_formed(value: &str, end: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    let take = if end > 0 && end <= units.len() {
        let before = units[end - 1];
        let after = units.get(end).copied();
        let splits = (0xd800..=0xdbff).contains(&before)
            && after.is_some_and(|u| (0xdc00..=0xdfff).contains(&u));
        if splits { end - 1 } else { end }
    } else {
        end.min(units.len())
    };
    String::from_utf16_lossy(&units[..take])
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// K1 (TS `matchAppCatalog`): trimmed, lower case; the first entry whose
/// slug or name is equal; else the first whose slug is the same featured
/// provider under another name.
pub fn match_app_catalog<'a>(
    catalog: &'a [ConnectionCatalogItem],
    app: &str,
) -> Option<&'a ConnectionCatalogItem> {
    let query = app.trim().to_lowercase();
    catalog
        .iter()
        .find(|entry| entry.slug.to_lowercase() == query || entry.name.to_lowercase() == query)
        .or_else(|| {
            catalog
                .iter()
                .find(|entry| featured_connectors_match(&entry.slug, &query))
        })
}

/// K2 (TS `appConnectCard`): description from the curated table; else
/// the catalog's with white space collapsed, and over 200 UTF-16 units
/// cut to 199 (well-formed), trimmed at the end, plus `…`.
pub fn app_connect_card(entry: &ConnectionCatalogItem) -> MessageBlock {
    let curated = APP_DESCRIPTIONS
        .iter()
        .find(|(slug, _)| {
            entry.slug.to_lowercase() == *slug || featured_connectors_match(&entry.slug, slug)
        })
        .map(|(_, description)| (*description).to_owned());
    let catalog_description = entry
        .description
        .as_deref()
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let description = curated.unwrap_or_else(|| {
        if utf16_len(&catalog_description) > 200 {
            format!(
                "{}\u{2026}",
                slice_well_formed(&catalog_description, 199).trim_end()
            )
        } else {
            catalog_description
        }
    });
    MessageBlock::AppConnect {
        organization_connection_id: None,
        connector_id: Some(entry.connector_id.clone()),
        provider: entry.slug.clone(),
        name: entry.name.clone(),
        description,
        logo: entry.logo.clone(),
        status: if entry.connected {
            AppConnectStatus::Connected
        } else {
            AppConnectStatus::Pending
        },
    }
}

/// K3 (TS `matchesAppConnection`): a block of kind `app_connect` with
/// the same connector (an absent one means the default connector) and
/// the same provider (any case, or the same featured provider). Works
/// on the stored JSON entry so unknown fields survive the write-back.
pub fn matches_app_connection(
    block: &Value,
    connector_id: &str,
    provider: &str,
    default_connector_id: &str,
) -> bool {
    let Some(object) = block.as_object() else {
        return false;
    };
    if object.get("kind").and_then(Value::as_str) != Some("app_connect") {
        return false;
    }
    let block_connector = object
        .get("connectorId")
        .and_then(Value::as_str)
        .unwrap_or(default_connector_id);
    if block_connector != connector_id {
        return false;
    }
    let Some(block_provider) = object.get("provider").and_then(Value::as_str) else {
        return false;
    };
    block_provider.eq_ignore_ascii_case(provider)
        || featured_connectors_match(block_provider, provider)
}

/// K3 (TS `connectedAppBlock`): the same block unless it is that app's
/// open card, which becomes `connected`.
pub fn connected_app_block(
    block: &Value,
    connector_id: &str,
    provider: &str,
    default_connector_id: &str,
) -> Value {
    if matches_app_connection(block, connector_id, provider, default_connector_id)
        && block.get("status").and_then(Value::as_str) != Some("connected")
    {
        let mut next = block.clone();
        if let Some(object) = next.as_object_mut() {
            object.insert("status".to_owned(), Value::String("connected".to_owned()));
        }
        next
    } else {
        block.clone()
    }
}

/// One built-in MCP preset as the onboarding flow reads it: id, name,
/// fixed URL, and whether it needs no credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresetDef {
    pub id: &'static str,
    pub name: &'static str,
    pub url: Option<&'static str>,
    pub no_auth: bool,
}

/// TS `mcpPresetForBlock`: the fixed-URL preset a card names, when the
/// card's connector is the preset connector and the preset has a URL.
pub fn mcp_preset_for_block(
    connector_id: Option<&str>,
    provider: &str,
) -> Option<&'static PresetDef> {
    if connector_id != Some(MCP_PRESET_CONNECTOR_ID) {
        return None;
    }
    MCP_SOURCE_PRESETS
        .iter()
        .find(|preset| preset.id.eq_ignore_ascii_case(provider) && preset.url.is_some())
}

/// TS `MCP_SOURCE_PRESETS` rows (id, name, url, noAuth), in order.
/// Generated from the TS table; a preset with no `url` (only its
/// editable `defaultUrl`) keeps `None` and never resolves.
pub const MCP_SOURCE_PRESETS: &[PresetDef] = &[
    PresetDef {
        id: "gmail",
        name: "Gmail",
        url: Some("https://gmailmcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "google-calendar",
        name: "Google Calendar",
        url: Some("https://calendarmcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "google-drive",
        name: "Google Drive",
        url: Some("https://drivemcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "google-docs",
        name: "Google Docs",
        url: Some("https://docsmcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "google-sheets",
        name: "Google Sheets",
        url: Some("https://sheetsmcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "google-slides",
        name: "Google Slides",
        url: Some("https://slidesmcp.googleapis.com/mcp/v1"),
        no_auth: false,
    },
    PresetDef {
        id: "slack",
        name: "Slack",
        url: Some("https://mcp.slack.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "github",
        name: "GitHub",
        url: Some("https://api.githubcopilot.com/mcp/readonly"),
        no_auth: false,
    },
    PresetDef {
        id: "linear",
        name: "Linear",
        url: Some("https://mcp.linear.app/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "notion",
        name: "Notion",
        url: Some("https://mcp.notion.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "atlassian",
        name: "Atlassian",
        url: Some("https://mcp.atlassian.com/v1/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "asana",
        name: "Asana",
        url: Some("https://mcp.asana.com/v2/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "hubspot",
        name: "HubSpot",
        url: Some("https://mcp.hubspot.com"),
        no_auth: false,
    },
    PresetDef {
        id: "stripe",
        name: "Stripe",
        url: Some("https://mcp.stripe.com"),
        no_auth: false,
    },
    PresetDef {
        id: "monday",
        name: "monday.com",
        url: Some("https://mcp.monday.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "clickup",
        name: "ClickUp",
        url: Some("https://mcp.clickup.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "airtable",
        name: "Airtable",
        url: Some("https://mcp.airtable.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "todoist",
        name: "Todoist",
        url: Some("https://ai.todoist.net/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "zapier",
        name: "Zapier",
        url: Some("https://mcp.zapier.com/api/mcp/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "canva",
        name: "Canva",
        url: Some("https://mcp.canva.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "miro",
        name: "Miro",
        url: Some("https://mcp.miro.com"),
        no_auth: false,
    },
    PresetDef {
        id: "sentry",
        name: "Sentry",
        url: Some("https://mcp.sentry.dev/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "supabase",
        name: "Supabase",
        url: Some("https://mcp.supabase.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "posthog",
        name: "PostHog",
        url: Some("https://mcp.posthog.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "paypal",
        name: "PayPal",
        url: Some("https://mcp.paypal.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "attio",
        name: "Attio",
        url: Some("https://mcp.attio.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "close",
        name: "Close",
        url: Some("https://mcp.close.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "granola",
        name: "Granola",
        url: Some("https://mcp.granola.ai/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "fireflies",
        name: "Fireflies",
        url: Some("https://api.fireflies.ai/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "otter",
        name: "Otter",
        url: Some("https://mcp.otter.ai/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "calendly",
        name: "Calendly",
        url: Some("https://mcp.calendly.com"),
        no_auth: false,
    },
    PresetDef {
        id: "cal",
        name: "Cal.com",
        url: Some("https://mcp.cal.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "basecamp",
        name: "Basecamp",
        url: Some("https://mcp.basecamp.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "webflow",
        name: "Webflow",
        url: Some("https://mcp.webflow.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "wix",
        name: "Wix",
        url: Some("https://mcp.wix.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "jotform",
        name: "Jotform",
        url: Some("https://mcp.jotform.com"),
        no_auth: false,
    },
    PresetDef {
        id: "klaviyo",
        name: "Klaviyo",
        url: Some("https://mcp.klaviyo.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "ramp",
        name: "Ramp",
        url: Some("https://mcp.ramp.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "mercury",
        name: "Mercury",
        url: Some("https://mcp.mercury.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "amplitude",
        name: "Amplitude",
        url: Some("https://mcp.amplitude.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "mixpanel",
        name: "Mixpanel",
        url: Some("https://mcp.mixpanel.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "neon",
        name: "Neon",
        url: Some("https://mcp.neon.tech/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "netlify",
        name: "Netlify",
        url: Some("https://netlify-mcp.netlify.app/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "prisma",
        name: "Prisma Postgres",
        url: Some("https://mcp.prisma.io/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "cloudflare-workers",
        name: "Cloudflare Workers",
        url: Some("https://bindings.mcp.cloudflare.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "cloudflare-observability",
        name: "Cloudflare Observability",
        url: Some("https://observability.mcp.cloudflare.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "buildkite",
        name: "Buildkite",
        url: Some("https://mcp.buildkite.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "socket",
        name: "Socket",
        url: Some("https://mcp.socket.dev"),
        no_auth: false,
    },
    PresetDef {
        id: "jam",
        name: "Jam",
        url: Some("https://mcp.jam.dev/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "tavily",
        name: "Tavily",
        url: Some("https://mcp.tavily.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "apify",
        name: "Apify",
        url: Some("https://mcp.apify.com"),
        no_auth: false,
    },
    PresetDef {
        id: "inbox-zero",
        name: "Inbox Zero",
        url: Some("https://www.getinboxzero.com/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "context7",
        name: "Context7",
        url: Some("https://mcp.context7.com/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "deepwiki",
        name: "DeepWiki",
        url: Some("https://mcp.deepwiki.com/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "exa",
        name: "Exa",
        url: Some("https://mcp.exa.ai/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "firecrawl",
        name: "Firecrawl",
        url: Some("https://mcp.firecrawl.dev/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "huggingface",
        name: "Hugging Face",
        url: Some("https://huggingface.co/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "microsoft-learn",
        name: "Microsoft Learn",
        url: Some("https://learn.microsoft.com/api/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "aws-knowledge",
        name: "AWS Knowledge",
        url: Some("https://knowledge-mcp.global.api.aws"),
        no_auth: true,
    },
    PresetDef {
        id: "cloudflare-docs",
        name: "Cloudflare Docs",
        url: Some("https://docs.mcp.cloudflare.com/mcp"),
        no_auth: true,
    },
    PresetDef {
        id: "composio",
        name: "Composio",
        url: Some("https://connect.composio.dev/mcp"),
        no_auth: false,
    },
    PresetDef {
        id: "postiz",
        name: "Postiz",
        url: Some("https://api.postiz.com/mcp-oauth-dynamic"),
        no_auth: false,
    },
    PresetDef {
        id: "executor",
        name: "Executor",
        url: None,
        no_auth: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(slug: &str, name: &str, connected: bool) -> ConnectionCatalogItem {
        ConnectionCatalogItem {
            connector_id: "managed".to_owned(),
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: None,
            logo: None,
            connected,
            no_auth: false,
            chat_app: None,
        }
    }

    #[test]
    fn match_exact_then_featured() {
        let catalog = vec![
            item("google-calendar", "Google Calendar", false),
            item("slack", "Slack", true),
        ];
        assert_eq!(
            match_app_catalog(&catalog, " Slack ").map(|e| e.slug.as_str()),
            Some("slack")
        );
        assert_eq!(
            match_app_catalog(&catalog, "googlecalendar").map(|e| e.slug.as_str()),
            Some("google-calendar")
        );
        assert_eq!(match_app_catalog(&catalog, "nope"), None);
    }

    #[test]
    fn card_curated_and_status() {
        let mut entry = item("slackbot", "Slack", false);
        entry.description = Some("ignored".to_owned());
        match app_connect_card(&entry) {
            MessageBlock::AppConnect {
                description,
                status,
                connector_id,
                provider,
                ..
            } => {
                assert_eq!(description, "Search, read, and send messages.");
                assert_eq!(status, AppConnectStatus::Pending);
                assert_eq!(connector_id.as_deref(), Some("managed"));
                assert_eq!(provider, "slackbot");
            }
            other => panic!("expected app_connect, got {other:?}"),
        }
        entry.connected = true;
        entry.slug = "gmail".to_owned();
        match app_connect_card(&entry) {
            MessageBlock::AppConnect { status, .. } => {
                assert_eq!(status, AppConnectStatus::Connected);
            }
            other => panic!("expected app_connect, got {other:?}"),
        }
    }

    #[test]
    fn card_description_collapsed_and_truncated() {
        let mut entry = item("custom", "Custom", false);
        entry.description = Some("  many\n\t spaces   here ".to_owned());
        match app_connect_card(&entry) {
            MessageBlock::AppConnect { description, .. } => {
                assert_eq!(description, "many spaces here");
            }
            other => panic!("expected app_connect, got {other:?}"),
        }
        entry.description = Some("a".repeat(201));
        match app_connect_card(&entry) {
            MessageBlock::AppConnect { description, .. } => {
                assert_eq!(description, format!("{}\u{2026}", "a".repeat(199)));
            }
            other => panic!("expected app_connect, got {other:?}"),
        }
        // Cut lands between the pair's units: 198 a's + emoji (2 units).
        entry.description = Some(format!("{}\u{1f600}tail", "a".repeat(198)));
        match app_connect_card(&entry) {
            MessageBlock::AppConnect { description, .. } => {
                assert_eq!(description, format!("{}\u{2026}", "a".repeat(198)));
            }
            other => panic!("expected app_connect, got {other:?}"),
        }
    }

    #[test]
    fn connected_block_rules() {
        let pending = json!({
            "kind": "app_connect", "provider": "Slack",
            "connectorId": "managed", "status": "pending", "extra": 1
        });
        let done = connected_app_block(&pending, "managed", "slack", "other");
        assert_eq!(done["status"], "connected");
        assert_eq!(done["extra"], 1);
        // Already connected, wrong connector, wrong provider: unchanged.
        let connected = json!({
            "kind": "app_connect", "provider": "slack",
            "connectorId": "managed", "status": "connected"
        });
        assert_eq!(
            connected_app_block(&connected, "managed", "slack", "x"),
            connected
        );
        assert_eq!(
            connected_app_block(&pending, "elsewhere", "slack", "x"),
            pending
        );
        assert_eq!(
            connected_app_block(&pending, "managed", "gmail", "x"),
            pending
        );
        // Absent connectorId means the default connector.
        let no_connector = json!({
            "kind": "app_connect", "provider": "google-calendar", "status": "pending"
        });
        let flipped = connected_app_block(&no_connector, "managed", "googlecalendar", "managed");
        assert_eq!(flipped["status"], "connected");
        // Non-card entries never change.
        let text = json!({ "kind": "text", "text": "hi" });
        assert_eq!(
            connected_app_block(&text, "managed", "slack", "managed"),
            text
        );
    }

    #[test]
    fn preset_lookup_rules() {
        let slack = mcp_preset_for_block(Some(MCP_PRESET_CONNECTOR_ID), "SLACK").unwrap();
        assert_eq!(slack.name, "Slack");
        assert_eq!(slack.url, Some("https://mcp.slack.com/mcp"));
        assert!(!slack.no_auth);
        assert_eq!(
            mcp_preset_for_block(Some(MCP_PRESET_CONNECTOR_ID), "context7").map(|p| p.no_auth),
            Some(true)
        );
        assert_eq!(mcp_preset_for_block(Some("other"), "slack"), None);
        assert_eq!(mcp_preset_for_block(None, "slack"), None);
        assert_eq!(
            mcp_preset_for_block(Some(MCP_PRESET_CONNECTOR_ID), "executor"),
            None
        );
        assert_eq!(
            mcp_preset_for_block(Some(MCP_PRESET_CONNECTOR_ID), "nope"),
            None
        );
    }

    #[test]
    fn slice_well_formed_units() {
        assert_eq!(slice_well_formed("abc", 2), "ab");
        assert_eq!(slice_well_formed("abc", 9), "abc");
        assert_eq!(
            slice_well_formed(&format!("a{}\u{1f600}", "b".repeat(3)), 4),
            "abbb"
        );
        // End=5 would split the pair (units 4,5), so it backs off to 4.
        assert_eq!(
            slice_well_formed(&format!("a{}\u{1f600}", "b".repeat(3)), 5),
            "abbb"
        );
    }
}
