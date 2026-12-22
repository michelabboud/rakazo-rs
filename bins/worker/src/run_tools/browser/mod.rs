//! The page browser tools (TOOL-19):
//! `browser_navigate`, `browser_snapshot` and
//! `browser_act` on the live browser of the
//! run's computer. TS: `pageBrowserTool` in
//! `run-tools-computer.ts` over the tool
//! functions in `browser/browser-tools.ts` and
//! the live shaping in `computer-browser.ts`
//! (the adapters page-browser module).

pub mod act;
pub mod downloads;
pub mod fill;
pub mod navigate;
pub mod snapshot;
pub mod upload;

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgConnection;

use rakazo_core::secret_values::redact_secrets;
use rakazo_core::workspace_paths::WorkspaceScope;

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolSpec};
use super::reply::ToolReply;
use downloads::Downloads;

/// The result limit the model reads (TS
/// `TOOL_RESULT_TEXT_LIMIT`, UTF-16 units).
pub const TOOL_RESULT_TEXT_LIMIT: usize = 12_000;

/// Whether the page browser tools are offered
/// for a run (TOOL-19 T19-1, computed at turn
/// load): the bot's computer is a graphical kind
/// that is available, not the person's own
/// machine, and its provider has a page browser.
/// Only the Docker provider answers browser
/// commands today (the supervisor route); the
/// takeover-hold term waits with TOOL-18's.
pub async fn page_browser_allowed(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    computer_off: bool,
) -> bool {
    if computer_off {
        return false;
    }
    let kind: Option<String> = sqlx::query_scalar(
        r#"SELECT c.kind FROM computers c
           WHERE c."spaceId" = $1 AND (
             EXISTS (SELECT 1 FROM bots b WHERE b."computerId" = c.id
                     AND b.id = $2 AND b."archivedAt" IS NULL)
             OR EXISTS (SELECT 1 FROM bots b WHERE c.scope = 'member'
                     AND c."memberBotId" = b.id AND b.id = $2
                     AND b."archivedAt" IS NULL
                     AND b."conversationMode" = 'private'))
           ORDER BY c."createdAt" DESC LIMIT 1"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten();
    let Some(kind) = kind else {
        return false;
    };
    if kind != "docker" {
        return false;
    }
    let capabilities = rakazo_adapters::computer_providers::sandbox_kind_capabilities(&kind);
    capabilities.unavailable != Some(true)
        && !capabilities.runs_on_user_machine
        && rakazo_adapters::computer_providers::descriptor(&kind).is_some()
}

/// Note where the browser now is (TS `seen`,
/// `run-tools-computer.ts`): a result's own
/// address is the run's page record; a failed or
/// unsure step leaves it uncertain, since the
/// page may have moved unreported.
pub(super) fn seen(ctx: &RunToolContext, result: &Value) {
    let url = result
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty());
    let unsure = result.get("ok") == Some(&Value::Bool(false))
        || result.get("uncertain") == Some(&Value::Bool(true));
    let mut state = ctx.screen.lock().expect("screen lock");
    if let Some(url) = url {
        state.page_url = Some(url.to_owned());
        state.page_url_uncertain = unsure;
    } else if unsure {
        state.page_url_uncertain = true;
    }
}

/// Whether a page-tool failure may point at the
/// desktop tools (TS `desktopTools`): graphical
/// tools are offered and `computer_act` is not
/// disabled for this bot.
pub(super) fn desktop_tools(ctx: &RunToolContext) -> bool {
    ctx.graphical_tools_allowed && !ctx.disabled_tools.contains("computer_act")
}

/// A page result as the model reads it (TS
/// `formatBrowserResult`): a fallback names the
/// desktop tools, or the takeover when there are
/// none; a dialog is never answered by page
/// tools. Without desktop tools the fallback
/// field itself is dropped.
pub(super) fn format_browser_result(result: Value, desktop: bool) -> Value {
    if result.get("fallback").and_then(Value::as_str) != Some("computer_act") {
        return result;
    }
    let dialog = result
        .get("dialog")
        .and_then(Value::as_str)
        .is_some_and(|dialog| !dialog.is_empty());
    let mut object = result.as_object().cloned().unwrap_or_default();
    if dialog {
        if !desktop {
            object.remove("fallback");
        }
        object.insert(
            "note".to_owned(),
            json!(if desktop {
                "Answer it with computer_act, or request_takeover if the user should decide. Do not repeat the step that opened it."
            } else {
                "Use request_takeover so the user can answer it. Do not repeat the step that opened it."
            }),
        );
    } else if desktop {
        object.insert(
            "note".to_owned(),
            json!("Page browser could not complete this step. Inspect the current state before continuing with computer_act if available, otherwise request_takeover. Do not replay completed or uncertain actions."),
        );
    } else {
        object.remove("fallback");
        object.insert(
            "note".to_owned(),
            json!("Page browser could not complete this step. The computer or its browser may still be starting, so call browser_snapshot again to check the page. Use request_takeover only if it keeps failing. Do not replay completed or uncertain actions."),
        );
    }
    Value::Object(object)
}

/// Take the run's hidden values out of a page
/// result (TS `redactBrowserResult`, T19-4b):
/// every string, raw and in the quoted form a
/// snapshot writes it in.
pub(super) fn redact_browser_value(value: &mut Value, secrets: &[String]) {
    let mut forms: Vec<String> = Vec::new();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        forms.push(secret.clone());
        let quoted = json!(secret).to_string();
        let inner = quoted
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
            .unwrap_or(&quoted)
            .to_owned();
        if inner != *secret {
            forms.push(inner);
        }
    }
    if forms.is_empty() {
        return;
    }
    fn walk(value: &mut Value, forms: &[String]) {
        match value {
            Value::String(text) => {
                let mut redacted = text.clone();
                for form in forms {
                    redacted = redact_secrets(&redacted, std::slice::from_ref(form));
                }
                *text = redacted;
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, forms)),
            Value::Object(object) => object.values_mut().for_each(|item| walk(item, forms)),
            _ => {}
        }
    }
    walk(value, &forms);
}

/// The reply a browser result becomes (TS
/// `browserResultForModel`): the `elements` list
/// repeats the tree, so a sized result reads as
/// text without it and keeps the whole as its
/// details; an unsized one goes as it is.
pub(super) fn reply_for_browser(result: Value) -> ToolReply {
    if let Value::Object(object) = &result
        && object.get("elements").is_some_and(Value::is_array)
        && object.get("tree").is_some_and(Value::is_string)
    {
        let mut view = object.clone();
        view.remove("elements");
        let text = serde_json::to_string(&Value::Object(view)).unwrap_or_default();
        if text.encode_utf16().count() <= TOOL_RESULT_TEXT_LIMIT {
            let mut reply = ToolReply::new(Value::String(text));
            reply.stored = Some(result);
            return reply;
        }
    }
    ToolReply::new(result)
}

/// A call turned down before anything ran (TS
/// `refusedInput`): settled, nothing changed.
pub(super) fn refused_input(error: &str) -> Value {
    json!({ "ok": false, "uncertain": false, "error": error })
}

/// The downloads folder and scope for one call.
pub(super) fn downloads_of(scope: &WorkspaceScope) -> Downloads {
    Downloads::new(scope)
}

fn offer_for(name: &'static str) -> super::registry::OfferFn {
    Arc::new(move |ctx: &RunToolContext| {
        if ctx.page_browser_allowed && ctx.computer.is_some() && !ctx.disabled_tools.contains(name)
        {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    })
}

/// Register the page browser tools (T19-1:
/// offered only when the run may use the page
/// browser; texts and schemas are TS's
/// `builtin-computer.tool-definition.ts`).
pub fn register(registrar: &mut super::registry::ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "browser_navigate",
            "Open a URL in the page browser on this bot's computer and return the page like browser_snapshot, or for a file download its saved path in downloads. Prefer this over pixel clicks for web pages. If the result includes fallback:\"computer_act\", use computer_act on the desktop browser instead.",
            Arc::new(|ctx, call| Box::pin(navigate::browser_navigate(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "http(s) URL to open." },
            },
            "required": ["url"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("browser_navigate");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "browser_snapshot",
            "Capture an accessibility-style snapshot of the current page with element refs (e1, e2, …). Use refs with browser_act. A dropdown lists its options, and a line says when page text or controls were cut off. query lists only the controls whose name, label or nearby text match it, from anywhere on the page. Frames follow the page, under their site. Prefer this over computer_observe for web pages. If loading is true, take another snapshot before deciding what the page shows. If fallback is computer_act, use the desktop tools instead.",
            Arc::new(|ctx, call| Box::pin(snapshot::browser_snapshot(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "maxLength": 200 },
            },
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("browser_snapshot");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "browser_act",
            format!(
                "Click or fill page elements by ref from browser_snapshot (kinds: {}). click is a real mouse click, and fill on a dropdown takes one of its options' visible labels or values. The result shows the page after the action, and a snapshot covers the whole page, so scrolling is rarely needed. upload attaches your files to a \"file upload\" element; use it instead of clicking upload buttons. fill_secret types one field of a login saved with request_secret, by its label, only on its sites (in a frame: only its own site); you never see the value. fill_card types an approved purchase's card or a saved card, only on its approved site; leave out ref to find the field, even in a payment frame. fill_code types a oneTimeCode once on its site, or with secret a login's authenticatorCode. fill_pay_token hands an approved purchase's pay token to its checkout; no ref. type presses keys like a keyboard and replaces the field's text; use it for code boxes and fields that ignore fill. For a code split into one box per digit, type the whole code once into the first box, and to correct it type it again. A file download, or a PDF a tab shows, is saved to Downloads and listed in downloads with its path; if its state is downloading, the file appears there when done. Prefer this over computer_act for web pages. If the result includes fallback:\"computer_act\", use computer_act instead.",
                rakazo_adapters::page_browser::BROWSER_ACT_KINDS.join(", ")
            ),
            Arc::new(|ctx, call| Box::pin(act::browser_act(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "actions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": {
                                "type": "string",
                                "enum": rakazo_adapters::page_browser::BROWSER_ACT_KINDS,
                            },
                            "ref": {
                                "type": "string",
                                "description": "Element ref from browser_snapshot. Optional for fill_card.",
                            },
                            "text": {
                                "type": "string",
                                "description": "Text for fill or type (type replaces the field's text).",
                            },
                            "paths": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Files to attach, for upload.",
                            },
                            "secret": {
                                "type": "string",
                                "description": "Saved login name for fill_secret, or for fill_code to type that login's authenticator code.",
                            },
                            "purchase": {
                                "type": "string",
                                "description": "Approved purchase id for fill_card or fill_pay_token.",
                            },
                            "card": {
                                "type": "string",
                                "description": "Saved card for fill_card, with site; each call asks the user.",
                            },
                            "site": {
                                "type": "string",
                                "description": "Checkout's HTTPS origin.",
                            },
                            "field": {
                                "type": "string",
                                "description": "The login field's label for fill_secret (username and password also name a login's first visible and first hidden field); number, expiry, cvc, postal_code for fill_card.",
                            },
                        },
                        "required": ["kind"],
                    },
                },
            },
            "required": ["actions"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.prepare = Some(super::pay_click::prepare("browser_act"));
        spec.offer = offer_for("browser_act");
        spec
    });
}
