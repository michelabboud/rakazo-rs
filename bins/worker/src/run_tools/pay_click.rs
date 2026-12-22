//! The pay-click gate (BIL-18 A2–A9, G1–G5): before
//! a `browser_act`/`computer_act` call presses, ask
//! the page browser whether the press would complete
//! a purchase; show the once-only card; count
//! against the spending limit just before the press.
//! TS roots: `payments/purchase-gate.ts`
//! (`detectPurchase`), `billing/spending-gate.ts`,
//! and the purchase block of `run-tool-request.ts`.

use std::sync::Arc;

use chrono::Utc;
use serde_json::{Map, Value, json};

use rakazo_adapters::computers::{
    PageBrowserCommand, PageBrowserResult, SandboxError, SandboxProvider,
};
use rakazo_contracts::billing::{SpendingCurrency, SpendingLimit, SpendingPeriod};
use rakazo_core::billing::page_amount::parse_page_amount;
use rakazo_core::billing::spending_text::format_minor_amount;
use rakazo_core::purchase_gate::{
    AmountSource, PurchaseApproval, PurchaseProbe, page_text, purchase_approval_of, purchase_card,
    purchase_probe, with_items,
};
use rakazo_core::secret_values::redact_secrets;
use rakazo_db::billing::spending::{PaymentInput, PaymentRefusal, RefusalKind};

use super::context::RunToolContext;
use super::reply::{ApprovalCard, PrepareFn, PreparedCall, ToolCall, ToolError};
use super::screen::PaymentCheck;

/// How a press that could not be checked is refused
/// (TS `UncheckedPress`): code and text for the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UncheckedPress {
    Opened,
    Dialog,
    DialogBatch,
    Unreadable,
}

impl UncheckedPress {
    pub fn refusal(self) -> (&'static str, &'static str) {
        match self {
            UncheckedPress::Opened => (
                "purchase_page_opened",
                "This presses on a page the same call opens, which couldn't be checked first, so nothing was pressed. Open the page first, then press in a separate call.",
            ),
            UncheckedPress::Dialog => (
                "purchase_dialog_unchecked",
                "A confirmation dialog is open and couldn't be checked for a payment, so nothing was pressed. Press Escape to cancel it, or stop and ask the user.",
            ),
            UncheckedPress::DialogBatch => (
                "purchase_dialog_batch",
                "A dialog is open on the page, so nothing was pressed. Answer it with a single press in its own call, then continue.",
            ),
            UncheckedPress::Unreadable => (
                "purchase_page_unreadable",
                "The page couldn't be read, so nothing was pressed. Reload the page or take a screenshot and try once more; if it still can't be read, stop and tell the user.",
            ),
        }
    }
}

const PAGE_CHANGED: (&str, &str) = (
    "purchase_page_changed",
    "The page changed since the user approved this purchase, so nothing was pressed. Look at the screen and try again.",
);
const NOT_APPROVED: (&str, &str) = (
    "purchase_not_approved",
    "This would complete a purchase, which the user has not approved, so nothing was pressed. Call the tool again with only that step; that asks the user.",
);
/// G4: the limit itself could not be read.
const LIMIT_UNREADABLE: &str =
    "The user's spending limit couldn't be checked, so nothing was paid. Try again.";

/// What the page browser answered about a press.
#[derive(Clone, Debug, PartialEq)]
pub enum Detected {
    Found(PurchaseApproval),
    Unchecked(UncheckedPress),
}

/// Whether a failed check means this computer cannot
/// check at all (TS `cannotCheck`): a page browser
/// from before the check, none at all, or a
/// supervisor from before it. Every other failure
/// refuses the press.
fn cannot_check(error: &str) -> bool {
    error == "unknown command: purchase_check"
        || error == rakazo_adapters::page_browser::DETACHED_MESSAGE
        || error == "Page browser is unavailable on this computer."
        || error == "page browser failed: 400"
        || error == "page browser failed: 404"
        || error == "page browser failed: 422"
}

/// The probe payload for one purchase check.
fn probe_payload(probe: &PurchaseProbe) -> Value {
    match probe {
        PurchaseProbe::Browser { actions, .. } => json!({
            "actions": actions.iter().map(|step| {
                step.ref_.as_ref().map_or_else(
                    || json!({ "kind": step.kind }),
                    |reference| json!({ "kind": step.kind, "ref": reference }),
                )
            }).collect::<Vec<_>>()
        }),
        PurchaseProbe::Desktop {
            enter,
            points,
            unplaced,
            ..
        } => json!({
            "desktop": true,
            "enter": enter,
            "unplaced": unplaced,
            "points": points.iter().map(|p| json!({ "x": p.x, "y": p.y })).collect::<Vec<_>>()
        }),
    }
}

fn probe_counts(probe: &PurchaseProbe) -> (usize, usize) {
    match probe {
        PurchaseProbe::Browser { presses, acts, .. } => (*presses, *acts),
        PurchaseProbe::Desktop { presses, acts, .. } => (*presses, *acts),
    }
}

/// Ask the page browser whether this call's press
/// would complete a purchase (TS `detectPurchase`).
/// A browser that cannot tell answers none.
pub async fn detect(
    ctx: &RunToolContext,
    name: &str,
    args: &Value,
) -> Result<Option<Detected>, ToolError> {
    let Some(probe) = purchase_probe(name, args) else {
        return Ok(None);
    };
    if !ctx.page_browser_allowed {
        return Ok(None);
    }
    let Some(computer) = &ctx.computer else {
        return Ok(None);
    };
    if computer.held_for_takeover() {
        return Ok(None);
    }
    if matches!(
        &probe,
        PurchaseProbe::Desktop {
            unchecked: true,
            ..
        }
    ) {
        return Ok(Some(Detected::Unchecked(UncheckedPress::Opened)));
    }
    let ready = match computer.get("tool", name).await {
        Ok(ready) => ready,
        Err(_) => {
            if ctx.signal.is_aborted() {
                return Err(ToolError::Failed("aborted".to_owned()));
            }
            return Ok(None);
        }
    };
    let (presses, acts) = probe_counts(&probe);
    let command = PageBrowserCommand {
        action: "purchase_check".to_owned(),
        payload: probe_payload(&probe),
    };
    // The probe presses nothing, so one retry after
    // a busy page's timeout is safe (TS purchaseCheck).
    let mut answer = ask_once(computer, &ready, command.clone()).await;
    if timed_out(&answer) {
        answer = ask_once(computer, &ready, command).await;
    }
    let payload = match shape_answer(answer) {
        Shaped::Cannot => return Ok(None),
        Shaped::Unreadable => {
            return Ok(Some(Detected::Unchecked(UncheckedPress::Unreadable)));
        }
        Shaped::Payload(payload) => payload,
    };
    // A dialog blocks the page: only the call's
    // first step reaches it, and only a harmless one
    // may be answered by a single press.
    if let Some(dialog) = payload
        .get("dialog")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        let harmless = dialog == "alert" || dialog == "beforeunload";
        if harmless && presses == 1 && acts == 1 {
            return Ok(None);
        }
        return Ok(Some(Detected::Unchecked(if harmless {
            UncheckedPress::DialogBatch
        } else {
            UncheckedPress::Dialog
        })));
    }
    let Some(purchase) = payload.get("purchase").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if purchase.get("reason").and_then(Value::as_str) == Some("unreadable") {
        return Ok(Some(Detected::Unchecked(UncheckedPress::Unreadable)));
    }
    let secrets = ctx.secret_values();
    let shown = |text: &str, max: usize| -> String {
        page_text(&redact_secrets(&page_text(text, 1_000), &secrets), max)
    };
    let steps: Vec<i64> = purchase
        .get("steps")
        .and_then(Value::as_array)
        .map(|steps| steps.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let approval = PurchaseApproval {
        steps,
        site: payload
            .get("site")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        label: shown(
            purchase
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            80,
        ),
        amount: shown(
            purchase
                .get("amount")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            40,
        ),
        amount_source: if purchase.get("amountFrom").and_then(Value::as_str) == Some("button") {
            AmountSource::Button
        } else {
            AmountSource::Page
        },
        total: purchase
            .get("total")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(|text| shown(text, 40)),
        items: with_items(purchase.get("items"), &shown),
    };
    Ok(Some(Detected::Found(approval)))
}

type CheckAnswer = Option<Result<PageBrowserResult, SandboxError>>;

async fn ask_once(
    computer: &crate::run_computer::RunComputer,
    ready: &crate::run_computer::ReadyComputer,
    command: PageBrowserCommand,
) -> CheckAnswer {
    computer
        .sandbox()
        .page_browser(&ready.reference, command, &computer.adapter_ctx(ready))
        .await
}

/// The answer's error text, from either refusal shape.
fn answer_error(answer: &CheckAnswer) -> Option<String> {
    match answer {
        Some(Err(error)) => Some(error.to_string()),
        Some(Ok(result)) => {
            let refused = result.payload.get("ok") != Some(&Value::Bool(true));
            refused
                .then(|| result.payload.get("error").and_then(Value::as_str))
                .flatten()
                .map(str::to_owned)
        }
        None => None,
    }
}

fn timed_out(answer: &CheckAnswer) -> bool {
    answer_error(answer).is_some_and(|text| {
        text.strip_prefix(rakazo_adapters::page_browser::PAGE_BROWSER_TIMED_OUT)
            .is_some_and(|rest| rest.starts_with(';'))
    })
}

/// A purchase check's answer, shaped (TS
/// `purchaseCheck`): the payload, cannot-check, or
/// unreadable.
enum Shaped {
    Payload(Map<String, Value>),
    Cannot,
    Unreadable,
}

fn shape_answer(answer: CheckAnswer) -> Shaped {
    let result = match answer {
        None => return Shaped::Cannot,
        Some(Err(error)) => {
            return if cannot_check(&error.to_string()) {
                Shaped::Cannot
            } else {
                Shaped::Unreadable
            };
        }
        Some(Ok(result)) => result,
    };
    let Some(object) = result.payload.as_object() else {
        return Shaped::Unreadable;
    };
    if object.get("ok") != Some(&Value::Bool(true)) {
        let error = object.get("error").and_then(Value::as_str).unwrap_or("");
        return if cannot_check(error) {
            Shaped::Cannot
        } else {
            Shaped::Unreadable
        };
    }
    Shaped::Payload(object.clone())
}

/// Whether the call pays with a wallet purchase's
/// card or pay token and no saved card (G2): counted
/// when the purchase was requested, so not again here.
pub fn pays_with_wallet(args: &Value) -> bool {
    let named = |step: &Value, key: &str| {
        step.get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    let empty = Vec::new();
    let steps = args
        .get("actions")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let wallet = steps.iter().any(|step| {
        step.get("kind").and_then(Value::as_str) == Some("fill_pay_token")
            || (step.get("kind").and_then(Value::as_str) == Some("fill_card")
                && named(step, "purchase"))
    });
    let saved = steps.iter().any(|step| {
        step.get("kind").and_then(Value::as_str) == Some("fill_card") && named(step, "card")
    });
    wallet && !saved
}

fn currency_code(currency: SpendingCurrency) -> &'static str {
    match currency {
        SpendingCurrency::Usd => "usd",
        SpendingCurrency::Eur => "eur",
        SpendingCurrency::Gbp => "gbp",
        SpendingCurrency::Ils => "ils",
    }
}

/// A pay click as a payment (G1): the larger of the
/// button amount and the page total when both read
/// in one currency, else unknown.
fn page_payment(
    user_id: &str,
    space_id: &str,
    bot_id: &str,
    thread_id: &str,
    operation_key: &str,
    purchase: &PurchaseApproval,
) -> PaymentInput {
    let read: Vec<_> = if purchase.site.is_empty() {
        Vec::new()
    } else {
        [
            purchase.amount.as_str(),
            purchase.total.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .filter_map(parse_page_amount)
        .collect()
    };
    let counted = (!read.is_empty()
        && read
            .iter()
            .all(|amount| amount.currency == read[0].currency))
    .then(|| read.iter().map(|amount| amount.amount).max().unwrap_or(0));
    PaymentInput {
        operation_key: operation_key.to_owned(),
        user_id: user_id.to_owned(),
        space_id: space_id.to_owned(),
        bot_id: bot_id.to_owned(),
        thread_id: thread_id.to_owned(),
        site: purchase.site.clone(),
        amount: counted,
        currency: counted.map(|_| currency_code(read[0].currency).to_owned()),
    }
}

/// What the bot is told when a payment is refused
/// by the spending limit (TS `spendingRefusalError`).
fn spending_refusal_error(refusal: &PaymentRefusal) -> String {
    let limit: &SpendingLimit = &refusal.limit;
    if refusal.kind == RefusalKind::Unchecked {
        return format!(
            "The total couldn't be read in {}, the currency of the user's spending limit, so it can't be counted against it and nothing was paid. Don't retry; tell the user.",
            currency_code(limit.currency).to_uppercase()
        );
    }
    let period = match limit.period {
        SpendingPeriod::Day => "a day",
        SpendingPeriod::Week => "a week",
        SpendingPeriod::Month => "a month",
        SpendingPeriod::None_ => "in total",
    };
    format!(
        "This would go over the user's spending limit of {} {} ({} spent), so nothing was paid. Don't retry; tell the user.",
        format_minor_amount(limit.amount, limit.currency),
        period,
        format_minor_amount(refusal.spent, limit.currency),
    )
}

/// The stored approval as the call carries it (the
/// shape the handler's stamped clicks read).
pub fn purchase_to_value(purchase: &PurchaseApproval) -> Value {
    let mut object = json!({
        "steps": purchase.steps,
        "site": purchase.site,
        "label": purchase.label,
        "amount": purchase.amount,
        "amountSource": match purchase.amount_source {
            AmountSource::Button => "button",
            AmountSource::Page => "page",
        },
    });
    if let Some(total) = &purchase.total
        && !total.is_empty()
    {
        object["total"] = json!(total);
    }
    if !purchase.items.is_empty() {
        object["items"] = json!(
            purchase
                .items
                .iter()
                .map(|item| json!({ "name": item.name, "amount": item.amount }))
                .collect::<Vec<_>>()
        );
    }
    object
}

fn refused(pair: (&'static str, &'static str)) -> ToolError {
    ToolError::refused(pair.0, pair.1)
}

/// `prepare` for the page tools (A2–A9, G3): strip a
/// model-sent approval, detect, recheck an approved
/// desktop press, precheck the limit, and set the
/// once-only card when a fresh payment is found.
pub fn prepare(name: &'static str) -> PrepareFn {
    Arc::new(
        move |ctx: Arc<RunToolContext>, mut prepared: PreparedCall| {
            Box::pin(async move {
                let given = prepared.args.get("purchaseApproval").cloned();
                let stripped = given.is_some();
                if let Some(object) = prepared.args.as_object_mut() {
                    object.remove("purchaseApproval");
                }
                let head = ctx.next_approved_replay();
                let head_this = head.as_ref().is_some_and(|next| next.kind == name);
                if head.is_some() && !head_this {
                    // Another approved request replays first;
                    // the executor refuses the ordering.
                    if stripped {
                        prepared.effect_request = prepared.args.clone();
                    }
                    return Ok(prepared);
                }
                let approved = if head_this {
                    head.as_ref()
                        .and_then(|next| purchase_approval_of(next.request.get("purchaseApproval")))
                } else {
                    None
                };
                if name == "computer_act"
                    && let Some(approved_purchase) = &approved
                {
                    match detect(&ctx, name, &prepared.args).await? {
                        Some(Detected::Unchecked(why)) => return Err(refused(why.refusal())),
                        Some(Detected::Found(now)) => {
                            let changed = now.site != approved_purchase.site
                                || now.label != approved_purchase.label
                                || now.amount == "?"
                                || now.total.as_deref() == Some("?")
                                || now.amount != approved_purchase.amount
                                || now.total.as_deref().unwrap_or_default()
                                    != approved_purchase.total.as_deref().unwrap_or_default();
                            if changed {
                                return Err(refused(PAGE_CHANGED));
                            }
                        }
                        None => return Err(refused(PAGE_CHANGED)),
                    }
                    if let Some(object) = prepared.args.as_object_mut() {
                        object.insert(
                            "purchaseApproval".to_owned(),
                            purchase_to_value(approved_purchase),
                        );
                    }
                    prepared.effect_request = prepared.args.clone();
                    return Ok(prepared);
                }
                let detected = match &approved {
                    Some(purchase) => Some(Detected::Found(purchase.clone())),
                    None => detect(&ctx, name, &prepared.args).await?,
                };
                match detected {
                    None => {
                        if stripped {
                            prepared.effect_request = prepared.args.clone();
                        }
                        Ok(prepared)
                    }
                    Some(Detected::Unchecked(why)) => Err(refused(why.refusal())),
                    Some(Detected::Found(purchase)) => {
                        if approved.is_none() && head_this {
                            return Err(refused(NOT_APPROVED));
                        }
                        if let Some(object) = prepared.args.as_object_mut() {
                            object.insert(
                                "purchaseApproval".to_owned(),
                                purchase_to_value(&purchase),
                            );
                        }
                        prepared.effect_request = prepared.args.clone();
                        if approved.is_some() {
                            return Ok(prepared);
                        }
                        // The run already paid at this site with
                        // a wallet card or token: no second card.
                        let wallet_paid_here = {
                            let mut screen = ctx.screen.lock().expect("screen lock");
                            screen.wallet_hosts.remove(&purchase.site)
                        };
                        if wallet_paid_here {
                            return Ok(prepared);
                        }
                        if !pays_with_wallet(&prepared.args) {
                            let input = page_payment(
                                &ctx.run.user_id,
                                &ctx.run.space_id,
                                &ctx.run.bot_id,
                                &ctx.run.thread_id,
                                "",
                                &purchase,
                            );
                            let refusal = rakazo_db::billing::spending::check_payment(
                                &ctx.deps.pool,
                                &input.user_id,
                                input.amount,
                                input.currency.as_deref(),
                                Utc::now(),
                            )
                            .await
                            .map_err(|_| ToolError::Storage)?;
                            if let Some(refusal) = refusal {
                                return Err(ToolError::refused(
                                    "spending_limit",
                                    spending_refusal_error(&refusal),
                                ));
                            }
                        }
                        let card = purchase_card(&purchase);
                        prepared.mandatory = true;
                        prepared.card = Some(ApprovalCard {
                            title: card.title,
                            lines: card.lines,
                        });
                        Ok(prepared)
                    }
                }
            })
        },
    )
}

/// The payment check counted just before a press
/// (G4/G5): records the approved purchase against
/// the limit, and releases it when the press
/// clearly never happened.
pub struct PayClickGate {
    pub pool: sqlx::PgPool,
}

#[async_trait::async_trait]
impl PaymentCheck for PayClickGate {
    async fn count_payment(&self, ctx: &RunToolContext, call: &ToolCall) -> Option<String> {
        let purchase = purchase_approval_of(call.args.get("purchaseApproval"))?;
        if pays_with_wallet(&call.args) {
            return None;
        }
        let input = page_payment(
            &ctx.run.user_id,
            &ctx.run.space_id,
            &ctx.run.bot_id,
            &ctx.run.thread_id,
            &call.effect_key,
            &purchase,
        );
        match rakazo_db::billing::spending::record_payment(&self.pool, &input, None).await {
            Ok(Some(refusal)) => Some(spending_refusal_error(&refusal)),
            Ok(None) => None,
            Err(_) => Some(LIMIT_UNREADABLE.to_owned()),
        }
    }

    async fn release_payment(&self, _ctx: &RunToolContext, call: &ToolCall) {
        if purchase_approval_of(call.args.get("purchaseApproval")).is_some()
            && !pays_with_wallet(&call.args)
            && let Err(error) =
                rakazo_db::billing::spending::release_payment(&self.pool, &call.effect_key).await
        {
            tracing::warn!(error = %error, "paid click release failed");
        }
    }
}
