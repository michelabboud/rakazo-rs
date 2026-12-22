//! `browser_act` (TOOL-19 T19-4): a batch of
//! steps by element ref, with saved values
//! resolved before the first step runs. TS
//! `browserActFromTool` in `browser-tools.ts`
//! over `pageBrowserTool` in
//! `run-tools-computer.ts`. The order is the
//! contract's J1 to J6: resolve all fills (each
//! resolver hides its values first), count an
//! approved purchase, claim the one code, ask
//! the page once with every origin, then settle
//! typed and restore from the outcome.

use std::sync::Arc;

use serde_json::{Value, json};

use rakazo_adapters::page_browser::{
    ApprovedClick, BrowserActInput, BrowserWireStep, CardFillTarget, PurchaseApproval,
};

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::super::screen::lease::screen_blocked;
use super::fill::{Fill, FillCall, FillGuard, FillReference, resolve_fill};
use super::upload::{resolve_uploads, upload_roots};
use super::{
    desktop_tools, downloads_of, format_browser_result, redact_browser_value, refused_input,
    reply_for_browser, seen,
};

/// The moved-site note (TS J6,
/// `run-tools-computer.ts`).
const MOVED_SITE_NOTE: &str =
    "The page moved to another of this login's sites. Call browser_act again to fill it there.";

/// A settled refusal with its completed count
/// (TS `refusedInput` plus `completed: 0`).
fn refused(error: &str) -> ToolReply {
    let mut result = refused_input(error);
    result["completed"] = json!(0);
    ToolReply::new(result)
}

/// The page URL's origin, for the J6 note: the
/// scheme and authority of the run's record.
fn page_origin(page_url: Option<&str>) -> String {
    let Some(url) = page_url else {
        return String::new();
    };
    let Some(scheme_end) = url.find("://") else {
        return String::new();
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    url[..scheme_end + 3 + authority_end].to_owned()
}

/// Stamp an approved purchase onto its click
/// steps (the approved rewrite): the helper may
/// press those clicks only as approved.
fn stamp_approved(wire: &mut [BrowserWireStep], approved: &PurchaseApproval) {
    for &index in &approved.steps {
        if let Some(BrowserWireStep::Click { approved: slot, .. }) = wire.get_mut(index) {
            *slot = Some(ApprovedClick {
                site: approved.site.clone(),
                label: approved.label.clone(),
                amount: approved.amount.clone(),
                total: approved.total.clone().unwrap_or_default(),
            });
        }
    }
}

/// The host of a fill's origin (TS
/// `new URL(origin).host`): a wallet card or pay
/// token typed there covers a later pay click on
/// that site (BIL-18 A9).
fn origin_host(origin: &str) -> Option<String> {
    let url = reqwest::Url::parse(origin).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// The common tail (TS `pageBrowserTool` after
/// the tool answers): a download marks the
/// computer dirty, a page step clears the
/// unchanged-visual streak, and the result
/// becomes the reply.
fn finish(
    ctx: &RunToolContext,
    computer: &crate::run_computer::RunComputer,
    result: Value,
) -> ToolReply {
    if result.get("downloads").is_some() {
        computer.mark_dirty();
    }
    {
        let mut state = ctx.screen.lock().expect("screen lock");
        state.streak = rakazo_core::computer_actions::unchanged_visual_streak_after_page_browser(
            &state.streak,
            "browser_act",
            &result,
        );
    }
    reply_for_browser(result)
}

/// `browser_act` (T19-4): resolve, count, claim,
/// ask once, then settle typed and restore.
pub async fn browser_act(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let computer = ctx
        .computer
        .clone()
        .ok_or_else(|| ToolError::Failed(super::super::files::NO_COMPUTER.to_owned()))?;
    if let Some(blocked) = screen_blocked(&ctx, false).await {
        return Ok(ToolReply::new(json!({ "error": blocked })));
    }
    computer.mark_dirty();
    // The computer is gotten before the steps
    // are read (TS argument evaluation), so even
    // a refused batch leaves it started.
    let ready = computer.get("tool", &call.name).await?;
    let approved =
        rakazo_adapters::page_browser::purchase_approval_of(call.args.get("purchaseApproval"));
    let steps = match rakazo_adapters::page_browser::parse_browser_actions(call.args.get("actions"))
    {
        Ok(steps) => steps,
        Err(message) => return Ok(refused(&message)),
    };
    let values = ctx.deps.fill_values.clone();
    let scope = super::super::files::core_scope(&ready, &ctx.run.bot_id);
    let roots = upload_roots(&scope);
    let mut wire: Vec<BrowserWireStep> = Vec::with_capacity(steps.len());
    let mut fills: Vec<(usize, Box<dyn FillGuard>)> = Vec::new();
    let mut code_fill: Option<(usize, Box<dyn FillGuard>)> = None;
    let mut login_fills: Vec<(usize, String, Vec<String>)> = Vec::new();
    // J1: every step resolved before anything runs.
    for step in steps {
        let index = wire.len();
        let page_url = ctx.screen.lock().expect("screen lock").page_url.clone();
        let fill_call = FillCall {
            index,
            page_url: page_url.as_deref(),
            login_approval: call.args.get("loginApproval"),
            card_approval: call.args.get("cardApproval"),
            purchase_approved: approved.is_some(),
        };
        match step {
            BrowserActInput::Click { reference } => {
                wire.push(BrowserWireStep::Click {
                    reference,
                    approved: None,
                });
            }
            BrowserActInput::Fill { reference, text } => {
                wire.push(BrowserWireStep::Fill {
                    reference: Some(reference),
                    text,
                    origin: None,
                    field: None,
                    card_field: None,
                });
            }
            BrowserActInput::Type { reference, text } => {
                wire.push(BrowserWireStep::Type { reference, text });
            }
            BrowserActInput::Upload { reference, paths } => {
                let resolved = match resolve_uploads(&scope, &paths) {
                    Ok(resolved) => resolved,
                    Err(message) => return Ok(refused(&message)),
                };
                wire.push(BrowserWireStep::Upload {
                    reference,
                    paths: resolved,
                    roots: roots.clone(),
                });
            }
            BrowserActInput::FillSecret {
                reference,
                secret,
                field,
            } => {
                let reference_kind = FillReference::Login {
                    secret,
                    field: Some(field),
                };
                let fill =
                    match resolve_fill(values.as_ref(), &ctx, &reference_kind, &fill_call).await {
                        Ok(fill) => fill,
                        Err(message) => return Ok(refused(&message)),
                    };
                login_fills.push((index, fill.origin.clone(), fill.sites.clone()));
                // Every page browser types "password" only into a
                // password field and "username" into a visible
                // login field.
                let field_name = if fill.hidden { "password" } else { "username" };
                let Fill {
                    text,
                    origin,
                    guard,
                    ..
                } = fill;
                if let Some(guard) = guard {
                    fills.push((index, guard));
                }
                wire.push(BrowserWireStep::Fill {
                    reference: Some(reference),
                    text,
                    origin: Some(origin),
                    field: Some(field_name.to_owned()),
                    card_field: None,
                });
            }
            BrowserActInput::FillCard {
                reference,
                field,
                target,
            } => {
                let reference_kind = match &target {
                    CardFillTarget::Purchase { purchase } => FillReference::PurchaseCard {
                        purchase: purchase.clone(),
                        field,
                    },
                    CardFillTarget::SavedCard { card, site } => FillReference::Card {
                        card: card.clone(),
                        field,
                        site: site.clone(),
                    },
                };
                let fill =
                    match resolve_fill(values.as_ref(), &ctx, &reference_kind, &fill_call).await {
                        Ok(fill) => fill,
                        Err(message) => return Ok(refused(&message)),
                    };
                if approved.is_none()
                    && matches!(target, CardFillTarget::Purchase { .. })
                    && let Some(host) = origin_host(&fill.origin)
                {
                    ctx.screen
                        .lock()
                        .expect("screen lock")
                        .wallet_hosts
                        .insert(host);
                }
                let Fill {
                    text,
                    origin,
                    guard,
                    ..
                } = fill;
                if let Some(guard) = guard {
                    fills.push((index, guard));
                }
                // Without a ref the browser finds
                // the field by its autocomplete
                // token (cardField); with one it
                // types into that field as a card.
                wire.push(match reference {
                    None => BrowserWireStep::Fill {
                        reference: None,
                        text,
                        origin: Some(origin),
                        field: Some("card".to_owned()),
                        card_field: Some(field),
                    },
                    Some(reference) => BrowserWireStep::Fill {
                        reference: Some(reference),
                        text,
                        origin: Some(origin),
                        field: Some("card".to_owned()),
                        card_field: None,
                    },
                });
            }
            BrowserActInput::FillCode { reference, secret } => {
                // One code is one fill: a second
                // in the same batch would only be
                // a replay.
                if code_fill.is_some() {
                    return Ok(refused("browser_act takes one fill_code at a time"));
                }
                let reference_kind = match &secret {
                    Some(secret) => FillReference::LoginCode {
                        secret: secret.clone(),
                    },
                    None => FillReference::GivenCode,
                };
                let fill =
                    match resolve_fill(values.as_ref(), &ctx, &reference_kind, &fill_call).await {
                        Ok(fill) => fill,
                        Err(message) => return Ok(refused(&message)),
                    };
                if fill.guard.is_none() {
                    return Ok(refused("This code could not be loaded."));
                }
                if matches!(reference_kind, FillReference::LoginCode { .. }) {
                    login_fills.push((index, fill.origin.clone(), fill.sites.clone()));
                }
                let Fill {
                    text,
                    origin,
                    guard,
                    ..
                } = fill;
                wire.push(BrowserWireStep::Fill {
                    reference: Some(reference),
                    text,
                    origin: Some(origin),
                    field: Some("code".to_owned()),
                    card_field: None,
                });
                code_fill = Some((index, guard.expect("guard checked above")));
            }
            BrowserActInput::FillPayToken { purchase } => {
                let reference_kind = FillReference::PayToken { purchase };
                let fill =
                    match resolve_fill(values.as_ref(), &ctx, &reference_kind, &fill_call).await {
                        Ok(fill) => fill,
                        Err(message) => return Ok(refused(&message)),
                    };
                let Some(merchant_account_id) = fill.merchant_account_id else {
                    return Ok(refused("This pay token could not be loaded."));
                };
                if approved.is_none()
                    && let Some(host) = origin_host(&fill.origin)
                {
                    ctx.screen
                        .lock()
                        .expect("screen lock")
                        .wallet_hosts
                        .insert(host);
                }
                wire.push(BrowserWireStep::PayToken {
                    text: fill.text,
                    origin: fill.origin,
                    merchant_account_id,
                });
            }
        }
    }
    if let Some(approved) = &approved {
        stamp_approved(&mut wire, approved);
    }
    // J2: an approved purchase is counted, then
    // the one code is claimed; a refused or
    // failed claim releases the purchase, and
    // the page was not asked.
    if approved.is_some()
        && let Some(refusal) = ctx.deps.payment_gate.count_payment(&ctx, &call).await
    {
        return Ok(refused(&refusal));
    }
    if let Some((_, guard)) = &code_fill {
        match guard.claim().await {
            Err(error) => {
                if approved.is_some() {
                    ctx.deps.payment_gate.release_payment(&ctx, &call).await;
                }
                let result = format_browser_result(
                    json!({
                        "ok": false,
                        "uncertain": true,
                        "error": error.to_string(),
                        "fallback": "computer_act",
                    }),
                    desktop_tools(&ctx),
                );
                return Ok(finish(&ctx, &computer, result));
            }
            Ok(Some(text)) => {
                if approved.is_some() {
                    ctx.deps.payment_gate.release_payment(&ctx, &call).await;
                }
                return Ok(refused(&text));
            }
            Ok(None) => {}
        }
    }
    // J3: the page is asked once, for the whole
    // batch, with the origin of each value.
    let downloads = downloads_of(&scope);
    let adapter = computer.adapter_ctx(&ready);
    let sandbox = computer.sandbox();
    let wire_values: Vec<Value> = wire.iter().map(BrowserWireStep::to_value).collect();
    let mut result = rakazo_adapters::page_browser_live::act(
        sandbox.as_ref(),
        &ready.reference,
        &wire_values,
        Some(downloads.folder()),
        &adapter,
    )
    .await;
    if ctx.signal.is_aborted() {
        // Asked with no answer, the page may have
        // typed any of them (J4's no-answer arm).
        for (_, guard) in &fills {
            guard.typed().await;
        }
        if let Some((_, guard)) = &code_fill {
            guard.typed().await;
        }
        return Err(ToolError::Failed("aborted".to_owned()));
    }
    seen(&ctx, &result);
    let completed = result
        .get("completed")
        .and_then(Value::as_f64)
        .map(|n| n as usize)
        .unwrap_or(0);
    let certain = result.get("uncertain") == Some(&Value::Bool(false));
    // J4: typed for every value the page may
    // have typed.
    for (fill_index, guard) in &fills {
        if !certain || completed > *fill_index {
            guard.typed().await;
        }
    }
    if let Some((code_index, guard)) = &code_fill
        && (!certain || completed > *code_index)
    {
        guard.typed().await;
    }
    // A purchase the page refused never went
    // through (J2's release).
    if let Some(approved) = &approved
        && !approved.steps.is_empty()
        && certain
        && approved
            .steps
            .iter()
            .min()
            .is_some_and(|first| completed <= *first)
    {
        ctx.deps.payment_gate.release_payment(&ctx, &call).await;
    }
    // J5: a code the page clearly refused goes
    // back; any doubt keeps it spent.
    if let Some((code_index, guard)) = &code_fill
        && certain
        && completed <= *code_index
        && let Err(error) = guard.restore().await
    {
        tracing::warn!(%error, "one-time code could not be restored");
    }
    super::downloads::with_bot_paths(&mut result, &downloads);
    let mut result = format_browser_result(result, desktop_tools(&ctx));
    redact_browser_value(&mut result, &ctx.secret_values());
    // J6: the run saw the page on one of a
    // login's sites, but it had moved to another;
    // only when that fill itself was surely
    // refused, with no word of its own from the
    // page.
    let now = page_origin(ctx.screen.lock().expect("screen lock").page_url.as_deref());
    if result.get("ok") == Some(&Value::Bool(false))
        && result.get("uncertain") == Some(&Value::Bool(false))
        && result.get("note").is_none()
        && login_fills.iter().any(|(index, origin, sites)| {
            *index == completed && *origin != now && sites.iter().any(|site| site == &now)
        })
        && let Some(object) = result.as_object_mut()
    {
        object.insert("note".to_owned(), json!(MOVED_SITE_NOTE));
    }
    Ok(finish(&ctx, &computer, result))
}
