//! What a call is, for the gate (TOOL-5 T5-1 to T5-5,
//! T5-10 to T5-12): built-in or connector identity,
//! batch actions, site sends, routine-write flags, and
//! the review-only derivations. TS:
//! `runs/tools/run-tool-gate.ts` (facts part),
//! `core/runs/action-approval.ts` (`batchActions`).
//!
//! Deviations: a batch approval scope resolves only
//! from route JSON fields (the async connector binding
//! arrives with ACC-23); `browser_act` page state is
//! not carried yet (TOOL-19), so its page target reads
//! as none; connected provider kinds are empty until
//! connector sources land.

use std::collections::HashMap;
use serde_json::{Map, Value};

use rakazo_contracts::integrations::ApprovalMode;
use rakazo_contracts::routines::{RoutineWatch, RoutineWatchKind};
use rakazo_core::approval_policy::{outbound_site_gate, site_sending_tool};
use rakazo_core::approval_rules::{
    AppToolRoute, approval_mode_from_preference, connector_tool_approval_identity,
};
use rakazo_core::approvals::{
    connector_tool_requires_approval, outside_run_tool_requires_approval, tool_requires_approval,
    tool_requires_explicit_approval,
};
use rakazo_core::review_predicates::{
    own_computer_action_needs_review, saved_context_write_needs_review, writes_routine_prompt,
};
use rakazo_core::sites::{normalized_http_url, url_site};

use super::trust::connector_trust_keys;
use super::super::context::RunToolContext;
use super::super::registry::ToolSpec;
use super::super::reply::PreparedCall;

/// TS `MAX_FETCH_URL_LENGTH`.
pub const MAX_FETCH_URL_LENGTH: usize = 2048;

const CATALOG_SEARCH: &str = "__catalog_search";
const CATALOG_LOAD: &str = "__catalog_load";

/// The product's own help pages (TS `RAKAZO_DOCS_URLS`):
/// fixed URLs, so fetching one carries nothing out.
const RAKAZO_DOCS_URLS: [&str; 23] = [
    "https://rakazo.com/docs.md",
    "https://rakazo.com/docs/bots-and-chats.md",
    "https://rakazo.com/docs/import-an-agent.md",
    "https://rakazo.com/docs/integrations.md",
    "https://rakazo.com/docs/messaging-apps.md",
    "https://rakazo.com/docs/routines.md",
    "https://rakazo.com/docs/computer.md",
    "https://rakazo.com/docs/memory.md",
    "https://rakazo.com/docs/skills.md",
    "https://rakazo.com/docs/approvals.md",
    "https://rakazo.com/docs/groups.md",
    "https://rakazo.com/docs/voice-and-calls.md",
    "https://rakazo.com/docs/models.md",
    "https://rakazo.com/docs/spaces.md",
    "https://rakazo.com/docs/bot-secrets.md",
    "https://rakazo.com/docs/account.md",
    "https://rakazo.com/docs/desktop-app.md",
    "https://rakazo.com/docs/mobile-app.md",
    "https://rakazo.com/docs/fleet-management.md",
    "https://rakazo.com/docs/build-a-plugin.md",
    "https://rakazo.com/docs/self-host.md",
    "https://rakazo.com/docs/self-host-configuration.md",
    "https://rakazo.com/changelog.md",
];

/// A refusal the facts stage already settles.
#[derive(Clone, Debug)]
pub struct FactRefusal {
    pub code: &'static str,
    pub message: String,
}

/// The batch a connector call dispatches.
#[derive(Clone, Debug)]
pub struct BatchFacts {
    pub actions: Vec<String>,
    pub complete: bool,
}

/// A batch approval scope from the route JSON.
#[derive(Clone, Debug)]
pub struct ApprovalScopeFacts {
    pub connection_id: Option<String>,
    pub connection_revision: Option<i64>,
}

/// Everything the decision reads about one call.
pub struct CallFacts {
    pub approval_name: String,
    pub approval_aliases: Vec<String>,
    pub approval_tool_names: Vec<String>,
    pub via_connector: bool,
    pub batch: Option<BatchFacts>,
    pub unidentified_action: bool,
    pub approval_scope: Option<ApprovalScopeFacts>,
    /// The scope could not be verified (T5-1).
    pub approval_scope_unresolved: bool,
    pub attaches_screenshot: bool,
    pub explicit_approval: bool,
    pub catalog_control_read: bool,
    pub tool_discovery_read: bool,
    /// Declared read-only per approval name.
    pub declared_read_only: HashMap<String, Option<bool>>,
    pub connector_kind: String,
    pub connector_trusts: Vec<String>,
    pub read_trusts: Option<Vec<String>>,
    pub connector_read_gated: bool,
    /// The normalized fetch URL and its site.
    pub site_url: Option<String>,
    pub site: Option<String>,
    pub site_new: bool,
    pub watch_kind: Option<RoutineWatchKind>,
    pub unattended_watch: bool,
    pub schedule_names_new_site: bool,
    pub routine_adds_events: bool,
    pub routine_written_after_outside: bool,
    pub saved_context_write_reviewed: bool,
    pub own_computer_action_reviewed: bool,
    pub review_only: bool,
    pub requires_approval_by_default: bool,
    /// `mandatory` (paying), unattended watch, or explicit.
    pub mandatory_in_any_run: bool,
    pub paying: bool,
    pub ignores_allow_rules: bool,
    pub asks_every_time: bool,
    pub gated: bool,
    pub mode: ApprovalMode,
    pub outside_screenshot: bool,
    /// The spec's route JSON, kept for the card builder.
    pub route: Option<Value>,
    /// An immediate refusal (bad fetch URL, unresolved
    /// approval scope), settled before any effect row.
    pub refusal: Option<FactRefusal>,
}

impl CallFacts {
    pub fn declared_read_only_for(&self, tool_name: &str) -> Option<bool> {
        self.declared_read_only
            .get(tool_name)
            .copied()
            .unwrap_or_default()
    }
}

fn args_map(args: &Value) -> Map<String, Value> {
    args.as_object().cloned().unwrap_or_default()
}

fn route_str<'a>(route: Option<&'a Value>, key: &str) -> Option<&'a str> {
    route?.get(key).and_then(Value::as_str)
}

fn route_bool(route: Option<&Value>, key: &str) -> bool {
    route
        .and_then(|route| route.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// TS `batchActions`: the actions a batch call runs;
/// `complete` is false when an entry names no action.
pub(crate) fn batch_actions(shape_items: &str, shape_action: &str, accepts_single: bool, scoped: bool, args: &Value) -> BatchFacts {
    let value = args.get(shape_items);
    let items: Vec<Value> = match value {
        Some(Value::Array(items)) => items.clone(),
        Some(single) if accepts_single => vec![single.clone()],
        _ => Vec::new(),
    };
    let mut actions: Vec<String> = Vec::new();
    let mut complete = !items.is_empty();
    for item in &items {
        let action = item.get(shape_action).and_then(Value::as_str);
        match action {
            Some(action) if !action.trim().is_empty() => {
                let name = if scoped {
                    action.to_owned()
                } else {
                    action.trim().to_owned()
                };
                if !actions.contains(&name) {
                    actions.push(name);
                }
            }
            _ => complete = false,
        }
    }
    BatchFacts { actions, complete }
}

/// TS `watchFromTool`: a routine watch from a tool
/// argument (object or JSON string), schema-checked.
pub fn watch_from_tool(value: Option<&Value>) -> Option<RoutineWatch> {
    let value = value?;
    let parsed: Value = match value {
        Value::String(text) => serde_json::from_str(text).ok()?,
        other => other.clone(),
    };
    serde_json::from_value(parsed).ok()
}

/// TS `asksRoutineEvents`: whether a tool `on` turns
/// any event on (webhook, git, chat, email).
pub fn asks_routine_events(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let parsed: Value = match value {
        Value::String(text) => match serde_json::from_str(text) {
            Ok(parsed) => parsed,
            Err(_) => return false,
        },
        other => other.clone(),
    };
    let Some(on) = parsed.as_object() else {
        return false;
    };
    ["webhook", "git", "chat", "email"]
        .iter()
        .any(|key| truthy(on.get(*key)))
}

/// Derive the gate facts for one prepared call.
pub async fn derive_facts(
    ctx: &RunToolContext,
    spec: &ToolSpec,
    prepared: &PreparedCall,
) -> Result<CallFacts, Box<dyn std::error::Error + Send + Sync>> {
    let name = prepared.name.as_str();
    let args = &prepared.args;
    let args_object = args_map(args);
    let route = spec.route.as_ref();
    let via_connector = prepared.via_connector;
    let declared = prepared.declared_read_only;

    // Batch actions and the approval scope (T5-1).
    let batch_shape = route.and_then(|route| route.get("batch"));
    let approval_scope_json = batch_shape.and_then(|batch| batch.get("approvalScope"));
    let approval_scope = approval_scope_json.map(|scope| ApprovalScopeFacts {
        connection_id: scope.get("connectionId").and_then(Value::as_str).map(str::to_owned),
        connection_revision: scope.get("connectionRevision").and_then(Value::as_i64),
    });
    let batch = batch_shape.map(|shape| {
        batch_actions(
            shape.get("items").and_then(Value::as_str).unwrap_or_default(),
            shape.get("action").and_then(Value::as_str).unwrap_or_default(),
            shape.get("acceptsSingle").and_then(Value::as_bool).unwrap_or(false),
            approval_scope.is_some(),
            args,
        )
    });
    // The scope binding resolves from route JSON fields
    // here; the async connector resolver is ACC-23.
    let approval_scope_unresolved = approval_scope.is_some()
        && !(batch.as_ref().is_some_and(|batch| batch.complete)
            && approval_scope
                .as_ref()
                .is_some_and(|scope| scope.connection_id.is_some()));
    let unidentified_action = batch
        .as_ref()
        .is_some_and(|batch| !batch.complete);

    let route_ref = route.and_then(|raw| {
        let connector_id = raw.get("connectorId").and_then(Value::as_str)?;
        let tool_name = raw.get("toolName").and_then(Value::as_str)?;
        Some(AppToolRoute {
            connection_id: raw.get("connectionId").and_then(Value::as_str),
            connector_id,
            resource_id: raw.get("resourceId").and_then(Value::as_str),
            tool_name,
        })
    });
    let previous_name = route_str(route, "previousName");
    let (approval_name, approval_aliases) =
        connector_tool_approval_identity(name, route_ref.as_ref(), previous_name);
    let attaches_screenshot =
        name == "attach_file" && args.get("screenshot") == Some(&Value::Bool(true));
    let approval_tool_names: Vec<String> = match &batch {
        Some(batch) if !batch.actions.is_empty() => batch.actions.clone(),
        _ => {
            let mut names = vec![approval_name.clone()];
            if attaches_screenshot {
                names.push("computer_observe".to_owned());
            }
            names
        }
    };
    let explicit_approval =
        tool_requires_explicit_approval(name) || route_bool(route, "explicitApproval");
    let route_tool_name = route_str(route, "toolName");
    let catalog_control_read = route_str(route, "connectionId").is_none()
        && route_str(route, "resourceId").is_none()
        && matches!(route_tool_name, Some(CATALOG_SEARCH | CATALOG_LOAD));
    let tool_discovery_read = catalog_control_read
        || (route_bool(route, "toolDiscovery") && declared != Some(false) && batch.is_none());
    let scoped = approval_scope.is_some();
    let declared_for = |tool_name: &str| -> Option<bool> {
        if scoped {
            Some(false)
        } else if tool_name == approval_name || tool_name == name || declared == Some(false) {
            declared
        } else {
            None
        }
    };
    let mut declared_read_only: HashMap<String, Option<bool>> = HashMap::new();
    for tool_name in &approval_tool_names {
        declared_read_only.insert(tool_name.clone(), declared_for(tool_name));
    }
    let connector_kind =
        rakazo_core::approvals::connector_kind_from_tool_name(&approval_name, &[]);
    let route_tuple = match (
        route_str(route, "connectorId"),
        route_str(route, "resourceId"),
    ) {
        (Some(connector), Some(resource)) => {
            Some((connector.to_owned(), resource.to_owned()))
        }
        _ => None,
    };

    // Site sends (T5-4/T5-5).
    let watch = if name == "schedule_create" {
        watch_from_tool(args.get("watch"))
    } else {
        None
    };
    let watch_kind = watch.as_ref().map(|watch| watch.kind);
    let url_watch = matches!(watch_kind, Some(RoutineWatchKind::Http | RoutineWatchKind::Restock));
    let sends_to_site = url_watch
        || (site_sending_tool(name)
            && (name == "web_fetch" || args.get("url").is_some()));
    let mut refusal: Option<FactRefusal> = None;
    if approval_scope_unresolved {
        refusal = Some(FactRefusal {
            code: "connector_actions_unresolved",
            message: "Could not verify every action on this connection.".to_owned(),
        });
    }
    let raw_url: Option<String> = if url_watch {
        watch.as_ref().and_then(|watch| watch.url.clone())
    } else if sends_to_site {
        args.get("url").map(|url| match url {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
    } else {
        None
    };
    let site_url = raw_url.as_deref().and_then(normalized_http_url);
    let site = site_url.as_deref().and_then(url_site);
    if sends_to_site && site.is_none() {
        refusal = Some(FactRefusal {
            code: "fetch_url_invalid",
            message: "url must be an http(s) URL".to_owned(),
        });
    } else if site_url
        .as_ref()
        .is_some_and(|url| url.chars().count() > MAX_FETCH_URL_LENGTH)
    {
        refusal = Some(FactRefusal {
            code: "fetch_url_too_long",
            message: format!("url must be at most {MAX_FETCH_URL_LENGTH} characters"),
        });
    }
    let trust = ctx.trust();
    let rules = trust.load_approval_rules().await?;
    let site_new = match (&site_url, &site) {
        (Some(url), Some(site)) => {
            let trusted = ctx.state.search_result_urls().contains(url)
                || (name == "web_fetch" && RAKAZO_DOCS_URLS.contains(&url.as_str()))
                || trust.load_trusted_sites().await?.contains(site);
            outbound_site_gate(site, trusted, &rules, name)
                != rakazo_core::approval_policy::GateOutcome::Allow
        }
        _ => false,
    };
    let connector_trusts = connector_trust_keys(
        batch.as_ref().map(|batch| batch.actions.as_slice()),
        route_tuple.as_ref(),
        &connector_kind,
        &[],
    );
    let tainted = ctx.is_run_tainted().await?;
    let watched_tool = if watch_kind == Some(RoutineWatchKind::Tool) {
        watch.as_ref().and_then(|watch| watch.tool.clone())
    } else {
        None
    };
    let read_trusts: Option<Vec<String>> = if let Some(watched) = &watched_tool {
        Some(connector_trust_keys(
            None,
            None,
            &rakazo_core::approvals::connector_kind_from_tool_name(watched, &[]),
            &[],
        ))
    } else if via_connector
        && !tool_discovery_read
        && !unidentified_action
        && !explicit_approval
        && approval_tool_names.iter().all(|tool_name| {
            !connector_tool_requires_approval(tool_name, declared_for(tool_name))
        })
    {
        Some(connector_trusts.clone())
    } else {
        None
    };
    let connector_read_gated = match &read_trusts {
        Some(keys) => {
            let trusted = trust.load_trusted_connectors().await?;
            tainted && !keys.iter().all(|key| trusted.contains(key))
        }
        None => false,
    };

    // Routine-write flags (T5-10).
    let unattended_watch = matches!(watch_kind, Some(RoutineWatchKind::Command)) || url_watch;
    let schedule_names_new_site = (name == "schedule_create"
        || name == "create_child_routine"
        || (name == "schedule_update" && args.get("prompt").is_some()))
        && tainted
        && trust
            .routine_names_new_site(args.get("prompt").and_then(Value::as_str).unwrap_or_default())
            .await?;
    let changes_mcp_watch = name == "schedule_update"
        && watch_from_tool(args.get("watch")).map(|watch| watch.kind) == Some(RoutineWatchKind::Mcp);
    let routine_adds_events = (name == "schedule_create"
        || name == "schedule_update"
        || name == "create_child_routine")
        && (asks_routine_events(args.get("on"))
            || watch_kind == Some(RoutineWatchKind::Mcp)
            || changes_mcp_watch)
        && tainted;
    let routine_written_after_outside = (name == "schedule_create"
        || name == "create_child_routine"
        || (name == "schedule_update"
            && (writes_routine_prompt(&args_object)
                || asks_routine_events(args.get("on"))
                || changes_mcp_watch)))
        && tainted;
    let saved_context_write_reviewed = saved_context_write_needs_review(name, tainted);

    // Own-computer review (T5-11): Auto mode only. The
    // browser page target arrives with TOOL-19.
    let preference = trust.load_auto_review_preference().await?;
    let mode = approval_mode_from_preference(preference.enabled, preference.skip_approvals);
    let opens_page = name == "browser_navigate" || name == "open_path";
    let page_target: Option<&Value> = if name == "open_path" {
        args.get("path")
    } else if name == "browser_navigate" {
        args.get("url")
    } else {
        None
    };
    let page_url = page_target
        .and_then(Value::as_str)
        .and_then(normalized_http_url);
    let page_site = page_url.as_deref().and_then(url_site);
    let page_site_given = match (&page_url, &page_site) {
        (Some(url), Some(site)) => {
            let trusted = (opens_page && ctx.state.search_result_urls().contains(url))
                || trust.load_trusted_sites().await?.contains(site);
            outbound_site_gate(site, trusted, &rules, name)
                == rakazo_core::approval_policy::GateOutcome::Allow
        }
        _ => false,
    };
    let own_computer_action_reviewed = own_computer_action_needs_review(
        name,
        &args_object,
        mode == ApprovalMode::Auto && tainted,
        page_site_given,
    );
    let review_only = connector_read_gated
        || saved_context_write_reviewed
        || own_computer_action_reviewed
        || (prepared.settings_change && tainted);
    let paying = prepared.mandatory;
    let requires_approval_by_default = prepared.held_for_approval
        || paying
        || unattended_watch
        || explicit_approval
        || routine_written_after_outside
        || site_new
        || unidentified_action
        || (!tool_discovery_read
            && approval_tool_names.iter().any(|tool_name| {
                tool_requires_approval(tool_name, via_connector, declared_for(tool_name))
                    || (!via_connector
                        && outside_run_tool_requires_approval(&ctx.run.trigger, tool_name))
            }));
    let mandatory_in_any_run = paying || unattended_watch || explicit_approval;
    let ignores_allow_rules = routine_written_after_outside || prepared.ignores_allow_rules;
    let asks_every_time = (unattended_watch
        || schedule_names_new_site
        || routine_adds_events
        || ignores_allow_rules)
        && !tool_requires_approval(name, via_connector, None);
    let outside_screenshot = attaches_screenshot && prepared.held_for_approval;

    Ok(CallFacts {
        approval_name,
        approval_aliases,
        approval_tool_names,
        via_connector,
        batch,
        unidentified_action,
        approval_scope,
        approval_scope_unresolved,
        attaches_screenshot,
        explicit_approval,
        catalog_control_read,
        tool_discovery_read,
        declared_read_only,
        connector_kind,
        connector_trusts,
        read_trusts,
        connector_read_gated,
        site_url,
        site,
        site_new,
        watch_kind,
        unattended_watch,
        schedule_names_new_site,
        routine_adds_events,
        routine_written_after_outside,
        saved_context_write_reviewed,
        own_computer_action_reviewed,
        review_only,
        requires_approval_by_default,
        mandatory_in_any_run,
        paying,
        ignores_allow_rules,
        asks_every_time,
        gated: requires_approval_by_default || review_only,
        mode,
        outside_screenshot,
        route: route.cloned(),
        refusal,
    })
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}
