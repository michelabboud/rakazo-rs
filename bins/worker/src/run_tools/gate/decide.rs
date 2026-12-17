//! The person gate's decision (TOOL-5 steps 3–4 of
//! the build): plan before recording (T5-14), the
//! resolved-rule decision (`plan_action_gate`), the
//! repeat-denied refusal (T5-16), the reviewer seam
//! (Judge asks until TOOL-7), and the pending card a
//! pause posts (T5-18/T5-19; `card.rs` builds it).
//! TS: `runs/tools/run-tool-gate.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlx::Row;

use rakazo_adapters::types::BoxFuture;
use rakazo_contracts::integrations::ApprovalMode;
use rakazo_core::approval_policy::{
    GateInput, GateOutcome, ResolvedApproval, RuleDecision, RuleSource, ToolRef, WrapperRef,
    decisive_action_approval_rules, plan_action_gate, repeats_denied_action,
    resolve_action_approval_for_tools,
};

use super::facts::{CallFacts, derive_facts};
use super::super::context::RunToolContext;
use super::super::execute::{CallGate, Decision, GatePlan, default_needs_person};
use rakazo_db::external_effects::EffectRow;
use super::super::registry::ToolSpec;
use super::super::reply::{ApprovalCard, PreparedCall, ToolError};

/// TS `DENIED_ACTION_ERROR`.
pub const DENIED_ACTION_ERROR: &str =
    "The user denied this action. Do not retry or rephrase it; tell the user and ask what they want instead.";

/// The T5-20 unattended expiry window.
pub const APPROVAL_EXPIRY_MS: i64 = 30 * 60_000;

/// What the reviewer answered for one call (TOOL-7
/// fills the implementation; until then Judge asks).
#[derive(Debug, Clone)]
pub enum ReviewOutcome {
    Pass,
    Flagged { reason: String },
    Failed { reason: String },
}

/// The approval model's verdict on one gated call.
pub trait CallReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        ctx: Arc<RunToolContext>,
        facts: &'a CallFacts,
        prepared: &'a PreparedCall,
    ) -> BoxFuture<'a, Result<ReviewOutcome, ToolError>>;
}

/// A pause waiting for its card to post (built by
/// `card.rs` at pause time from these facts).
pub struct CardPending {
    pub review_reason: Option<String>,
    pub facts: Arc<CallFacts>,
    pub row_id: String,
    pub effect_key: String,
    pub card: Option<ApprovalCard>,
    pub effect_request: Value,
    pub args: Value,
    pub name: String,
}

/// Per-run gate state: facts per execution and the
/// card requests already in flight this turn.
#[derive(Default)]
pub struct PersonGateState {
    pub facts: Mutex<HashMap<String, Arc<CallFacts>>>,
    pub cards: Mutex<HashMap<String, CardPending>>,
    pub card_requested: Mutex<bool>,
}

impl PersonGateState {
    pub fn facts_for(&self, execution_id: &str) -> Option<Arc<CallFacts>> {
        self.facts
            .lock()
            .ok()
            .and_then(|facts| facts.get(execution_id).cloned())
    }

    pub fn store_facts(&self, execution_id: &str, facts: Arc<CallFacts>) {
        if let Ok(mut slot) = self.facts.lock() {
            slot.insert(execution_id.to_owned(), facts);
        }
    }

    pub fn take_facts(&self, execution_id: &str) -> Option<Arc<CallFacts>> {
        self.facts
            .lock()
            .ok()
            .and_then(|mut slot| slot.remove(execution_id))
    }

    /// Marks the turn's one shared card request taken;
    /// false when another call already took it (T5-18).
    pub fn take_card_request(&self) -> bool {
        let Ok(mut slot) = self.card_requested.lock() else {
            return false;
        };
        if *slot {
            return false;
        }
        *slot = true;
        true
    }

    pub fn store_card(&self, execution_id: &str, card: CardPending) {
        if let Ok(mut slot) = self.cards.lock() {
            slot.insert(execution_id.to_owned(), card);
        }
    }

    pub fn take_card(&self, execution_id: &str) -> Option<CardPending> {
        self.cards
            .lock()
            .ok()
            .and_then(|mut slot| slot.remove(execution_id))
    }
}

/// The gate that asks the person (or the reviewer).
pub struct PersonGate {
    pub reviewer: Option<Arc<dyn CallReviewer>>,
}

impl PersonGate {
    pub fn new(reviewer: Option<Arc<dyn CallReviewer>>) -> Self {
        Self { reviewer }
    }

    fn state(ctx: &RunToolContext) -> Arc<PersonGateState> {
        ctx.areas.get_or_init::<PersonGateState>()
    }

    /// Mark what this run was given (T5-29): a reviewed
    /// or allowed site send trusts the site; an allowed
    /// connector call trusts its connections.
    fn mark_given(ctx: &RunToolContext, facts: &CallFacts, prepared: &PreparedCall) {
        if let Some(site) = &facts.site {
            ctx.trust().mark_site_trusted(site);
        }
        if facts.via_connector {
            ctx.trust().mark_connectors_trusted(&facts.connector_trusts);
        }
        let _ = prepared;
    }
}

fn storage(error: impl std::fmt::Display) -> ToolError {
    tracing::warn!(error = %error, "person gate storage failure");
    ToolError::Storage
}

/// TS `blockingRuleSuffix`.
fn blocking_rule_suffix(resolved: &ResolvedApproval, rules: &[rakazo_contracts::integrations::ActionApprovalRule]) -> String {
    let labels: Vec<String> = decisive_action_approval_rules(resolved, rules)
        .iter()
        .filter_map(|&index| rules.get(index))
        .map(|rule| {
            let value = rule.match_value.split_whitespace().collect::<Vec<_>>().join(" ");
            let shown = if rule.match_kind == rakazo_contracts::integrations::ActionApprovalMatchKind::ConnectionTool {
                value.clone()
            } else {
                value
            };
            serde_json::to_string(&approval_rule_label(rule, &shown)).unwrap_or_default()
        })
        .collect();
    if labels.is_empty() {
        String::new()
    } else if labels.len() == 1 {
        format!(" by the saved rule {}", labels[0])
    } else {
        format!(" by the saved rules {}", labels.join(", "))
    }
}

/// Simplified TS `approvalRuleLabel` for refusal text.
fn approval_rule_label(rule: &rakazo_contracts::integrations::ActionApprovalRule, value: &str) -> String {
    use rakazo_contracts::integrations::ActionApprovalMatchKind as Kind;
    match rule.match_kind {
        Kind::Tool => value.to_owned(),
        Kind::Site => format!("site {value}"),
        _ => value.to_owned(),
    }
}

impl CallGate for PersonGate {
    fn plan<'a>(
        &'a self,
        ctx: Arc<RunToolContext>,
        spec: &'a ToolSpec,
        prepared: &'a mut PreparedCall,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Result<GatePlan, ToolError>> {
        Box::pin(async move {
            let facts = derive_facts(&ctx, spec, prepared)
                .await
                .map_err(storage)?;
            if let Some(refusal) = &facts.refusal {
                return Ok(GatePlan::Refuse {
                    code: refusal.code,
                    message: refusal.message.clone(),
                });
            }
            // The normalized URL is what the effect row,
            // the card, and the handler all see (T5-4).
            if let Some(url) = &facts.site_url {
                let watch_send = matches!(
                    facts.watch_kind,
                    Some(rakazo_contracts::routines::RoutineWatchKind::Http)
                        | Some(rakazo_contracts::routines::RoutineWatchKind::Restock)
                );
                if watch_send {
                    rewrite_watch_url(&mut prepared.args, url);
                    rewrite_watch_url(&mut prepared.effect_request, url);
                } else {
                    if prepared.args.get("url").is_some() {
                        prepared.args["url"] = Value::String(url.clone());
                    }
                    if prepared.effect_request.get("url").is_some() {
                        prepared.effect_request["url"] = Value::String(url.clone());
                    }
                }
            }
            // ACC-24 (G4): a connected computer that cannot
            // run this tool refuses before any card or row.
            if rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS
                .contains(&prepared.name.as_str())
                && prepared.approved_key.is_none()
                && ctx
                    .approved_replays_snapshot()
                    .first()
                    .map(|replay| replay.kind != prepared.name)
                    .unwrap_or(true)
            {
                let blocked = match ctx.trust().load_approval_rules().await {
                    Ok(rules) => resolve_call(&facts, prepared, &rules).decision
                        == RuleDecision::Deny,
                    Err(_) => false,
                };
                let verdict = super::super::user_computer::decide::verdict(
                    &ctx,
                    facts.mode,
                    blocked,
                    prepared,
                )
                .await;
                if verdict == super::super::user_computer::decide::UcVerdict::Ask
                    && let Some(message) = super::super::user_computer::mismatch(
                        &ctx,
                        &prepared.name.clone(),
                        &prepared.args,
                    )
                    .await
                {
                    return Ok(GatePlan::Refuse {
                        code: "user_computer_unsupported",
                        message,
                    });
                }
            }
            Self::state(&ctx).store_facts(execution_id, Arc::new(facts));
            Ok(GatePlan::Proceed)
        })
    }

    fn needs_person(
        &self,
        ctx: &RunToolContext,
        prepared: &PreparedCall,
        spec: &ToolSpec,
        execution_id: &str,
    ) -> bool {
        let own_computer = rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS
            .contains(&prepared.name.as_str());
        match Self::state(ctx).facts_for(execution_id) {
            Some(facts) => {
                facts.gated || own_computer || default_needs_person(ctx, prepared, spec)
            }
            None => own_computer || default_needs_person(ctx, prepared, spec),
        }
    }

    fn decide<'a>(
        &'a self,
        ctx: Arc<RunToolContext>,
        prepared: &'a PreparedCall,
        row: Option<&'a EffectRow>,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            let Some(facts) = Self::state(&ctx).take_facts(execution_id) else {
                // Plan always precedes decide in the
                // executor; a miss runs the call.
                tracing::warn!(execution_id, "person gate decide without planned facts");
                return Decision::Run { reviewed: false };
            };
            decide_with_facts(self, ctx, prepared, row, execution_id, facts).await
        })
    }
}

fn rewrite_watch_url(value: &mut Value, url: &str) {
    if let Some(watch) = value.get_mut("watch")
        && watch.get("url").is_some()
    {
        watch["url"] = Value::String(url.to_owned());
    }
}

/// Resolve the standing rules for one call (the
/// resolution `decide_with_facts` and the plan's
/// own-computer check share).
fn resolve_call(
    facts: &CallFacts,
    prepared: &PreparedCall,
    rules: &[rakazo_contracts::integrations::ActionApprovalRule],
) -> ResolvedApproval {
    let name = prepared.name.as_str();
    let alias_refs: Vec<&str> = facts
        .approval_aliases
        .iter()
        .map(String::as_str)
        .collect();
    let tools: Vec<ToolRef<'_>> = facts
        .approval_tool_names
        .iter()
        .map(|tool_name| ToolRef {
            name: tool_name,
            aliases: if tool_name == &facts.approval_name {
                &alias_refs
            } else {
                &[]
            },
            connector_kind: facts.via_connector.then_some(facts.connector_kind.as_str()),
            read_only: facts.declared_read_only_for(tool_name),
            connection_id: facts.approval_scope.as_ref().and_then(|scope| scope.connection_id.as_deref()),
            connection_revision: facts.approval_scope.as_ref().and_then(|scope| scope.connection_revision),
        })
        .collect();
    let wrapper = WrapperRef {
        tool: ToolRef {
            name,
            aliases: &alias_refs,
            connector_kind: facts.via_connector.then_some(facts.connector_kind.as_str()),
            read_only: prepared.declared_read_only,
            connection_id: facts.approval_scope.as_ref().and_then(|scope| scope.connection_id.as_deref()),
            connection_revision: facts.approval_scope.as_ref().and_then(|scope| scope.connection_revision),
        },
        force_ask: facts.approval_scope.is_some(),
    };
    resolve_action_approval_for_tools(&tools, Some(&wrapper), facts.site.as_deref(), rules)
}

async fn decide_with_facts(
    gate: &PersonGate,
    ctx: Arc<RunToolContext>,
    prepared: &PreparedCall,
    row: Option<&EffectRow>,
    execution_id: &str,
    facts: Arc<CallFacts>,
) -> Decision {
    let name = prepared.name.as_str();
    // A run that already waits keeps its card (T5-17).
    let run_status: Option<String> = sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(&ctx.run.run_id)
        .fetch_optional(&ctx.deps.pool)
        .await
        .ok()
        .flatten();
    if run_status.as_deref() == Some("waiting_input") {
        return Decision::Paused;
    }
    let trust = ctx.trust();
    let rules = match trust.load_approval_rules().await {
        Ok(rules) => rules,
        Err(error) => {
            let _ = storage(error);
            return Decision::Refuse {
                code: "approval_unavailable",
                message: format!(
                    "{} needs the owner's approval, which is not available yet.",
                    prepared.name
                ),
            };
        }
    };
    let tainted = ctx.is_run_tainted().await.unwrap_or(false);

    // Repeat-denied (T5-16): a refusal carries a result,
    // so only real denies match; the repeat is refused
    // without asking again.
    if !facts.mandatory_in_any_run
        && !facts.unidentified_action
        && !matches!(name, "web_fetch" | "secret_request" | "request_secret" | "connect_app")
    {
        let denied_rows = sqlx::query(
            r#"SELECT request, result FROM external_effects
               WHERE "runId" = $1 AND status = 'denied' AND kind = $2"#,
        )
        .bind(&ctx.run.run_id)
        .bind(&facts.approval_name)
        .fetch_all(&ctx.deps.pool)
        .await
        .unwrap_or_default();
        let denied_args: Vec<Value> = denied_rows
            .iter()
            .filter(|row| row.get::<Option<Value>, _>("result").is_none())
            .map(|row| row.get::<Value, _>("request"))
            .collect();
        if repeats_denied_action(&facts.approval_name, &prepared.args, &denied_args) {
            return Decision::Refuse {
                code: "action_denied_repeat",
                message: DENIED_ACTION_ERROR.to_owned(),
            };
        }
    }

    if !facts.gated
        && !rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS.contains(&name)
    {
        return Decision::Run { reviewed: false };
    }

    let resolved = resolve_call(&facts, prepared, &rules);
    let mode = if name == "suggest_approval_rule" && facts.mode == ApprovalMode::Never {
        ApprovalMode::Ask
    } else {
        facts.mode
    };
    let owner_started = matches!(
        ctx.source,
        super::super::context::RunSource::OwnerStarted
            | super::super::context::RunSource::PrivateChat
            | super::super::context::RunSource::Group
    );
    let steerable = mode == ApprovalMode::Never
        && (facts.outside_screenshot
            || ((name == "respond_agent_connection" || name == "place_call")
                && (!owner_started || tainted)));
    // ACC-24 (G1/G2): the own-computer tools take the
    // computer gate's verdict instead of the mode plan.
    let uc_verdict = if rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS
        .contains(&name)
    {
        Some(
            super::super::user_computer::decide::verdict(
                &ctx,
                facts.mode,
                resolved.decision == RuleDecision::Deny,
                prepared,
            )
            .await,
        )
    } else {
        None
    };
    if let Some(super::super::user_computer::decide::UcVerdict::Allow) = uc_verdict {
        return Decision::Run { reviewed: false };
    }
    let outcome = match uc_verdict {
        Some(super::super::user_computer::decide::UcVerdict::Ask) => GateOutcome::Ask,
        Some(super::super::user_computer::decide::UcVerdict::DenyBlocked) => GateOutcome::Deny,
        _ => plan_action_gate(&GateInput {
            resolved: &resolved,
            mode,
            mandatory: facts.mandatory_in_any_run,
            steerable,
            consequential: facts.requires_approval_by_default,
            review_only: facts.review_only,
            checker_configured: gate.reviewer.is_some(),
            new_destination: facts.site_new,
            purchase: facts.paying,
        }),
    };
    match outcome {
        GateOutcome::Allow => {
            PersonGate::mark_given(&ctx, &facts, prepared);
            Decision::Run { reviewed: false }
        }
        GateOutcome::Deny => {
            let message = if resolved.decision == RuleDecision::Deny {
                format!(
                    "{name} is blocked in this space{}. Don't try it another way; tell the user it's blocked.",
                    blocking_rule_suffix(&resolved, &rules)
                )
            } else if resolved.source == RuleSource::StaleConnection {
                "The MCP connection changed and needs fresh approval. This space is set to Never ask."
                    .to_owned()
            } else {
                format!(
                    "{name} needs the owner's approval because it could have been asked for by someone else, and this space never asks. Don't retry; tell the user."
                )
            };
            Decision::Refuse {
                code: "approval_denied",
                message,
            }
        }
        GateOutcome::Judge => match &gate.reviewer {
            None => ask_card(&ctx, prepared, row, execution_id, facts, None),
            Some(reviewer) => {
                match reviewer.review(Arc::clone(&ctx), &facts, prepared).await {
                    Ok(ReviewOutcome::Pass) => {
                        PersonGate::mark_given(&ctx, &facts, prepared);
                        Decision::Run { reviewed: true }
                    }
                    Ok(ReviewOutcome::Flagged { reason }) => {
                        ask_card(&ctx, prepared, row, execution_id, facts, Some(reason))
                    }
                    Ok(ReviewOutcome::Failed { reason }) => Decision::Refuse {
                        code: "review_failed",
                        message: format!(
                            "Auto Review could not check this. {reason} Do not retry or rephrase it; tell the user."
                        ),
                    },
                    Err(_) => Decision::Refuse {
                        code: "review_failed",
                        message: "Auto Review could not check this. Do not retry or rephrase it; tell the user."
                            .to_owned(),
                    },
                }
            }
        },
        GateOutcome::Ask => ask_card(&ctx, prepared, row, execution_id, facts, None),
    }
}

/// Store the pending card and pause (T5-18 sharing:
/// one shared card request per turn).
fn ask_card(
    ctx: &RunToolContext,
    prepared: &PreparedCall,
    row: Option<&EffectRow>,
    execution_id: &str,
    facts: Arc<CallFacts>,
    review_reason: Option<String>,
) -> Decision {
    let state = PersonGate::state(ctx);
    if !state.take_card_request() {
        return Decision::Paused;
    }
    let Some(row) = row else {
        return Decision::Paused;
    };
    state.store_card(
        execution_id,
        CardPending {
            review_reason,
            facts,
            row_id: row.id.clone(),
            effect_key: row.idempotency_key.clone(),
            card: prepared.card.clone(),
            effect_request: prepared.effect_request.clone(),
            args: prepared.args.clone(),
            name: prepared.name.clone(),
        },
    );
    Decision::Paused
}
