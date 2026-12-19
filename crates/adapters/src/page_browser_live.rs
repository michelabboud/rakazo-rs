//! The live page browser's answer shaping
//! (TOOL-19): the commands run against the
//! computer's browser and their results are
//! confirmed and shaped (TS
//! `ComputerBrowserProvider` in
//! `computers/screens/computer-browser.ts`).
//! A missing provider answers detached, a
//! refusal before the page is settled with
//! nothing done, and any other failure is
//! uncertain for `act` alone.

use serde_json::{Map, Value, json};

use crate::computers::{PageBrowserCommand, SandboxError, SandboxProvider};
use crate::page_browser::{DETACHED_MESSAGE, act_command, navigate_command, snapshot_command};
use crate::types::AdapterContext;

fn str_field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    object.get(name).and_then(Value::as_str)
}

fn bool_field(object: &Map<String, Value>, name: &str) -> bool {
    object.get(name) == Some(&Value::Bool(true))
}

/// Files the call's page downloaded, which the
/// helper lists even when a later step failed
/// (TS `downloadsOf`).
fn with_downloads(mut out: Map<String, Value>, live: &Map<String, Value>) -> Map<String, Value> {
    if let Some(downloads) = live.get("downloads").filter(|v| v.is_array()) {
        out.insert("downloads".to_owned(), downloads.clone());
    }
    out
}

/// What the helper reports about the page beyond
/// its contents: a closed alert, or a dialog
/// still open (TS `pageNotice`).
fn with_page_notice(mut out: Map<String, Value>, live: &Map<String, Value>) -> Map<String, Value> {
    if let Some(note) = str_field(live, "note") {
        out.insert("note".to_owned(), json!(note));
    }
    if let Some(dialog) = str_field(live, "dialog") {
        out.insert("dialog".to_owned(), json!(dialog));
    }
    out
}

/// The snapshot tree from its elements (TS
/// `formatTree`): one line per control.
pub fn format_tree(elements: &[Value]) -> String {
    if elements.is_empty() {
        return "(no interactive elements)".to_owned();
    }
    elements
        .iter()
        .map(|element| {
            let role = element.get("role").and_then(Value::as_str).unwrap_or("");
            let name = element.get("name").and_then(Value::as_str).unwrap_or("");
            let reference = element.get("ref").and_then(Value::as_str).unwrap_or("");
            let value = element
                .get("value")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            match value {
                Some(value) => format!(
                    "- {role} {} [{reference}] value={}",
                    json!(name),
                    json!(value)
                ),
                None => format!("- {role} {} [{reference}]", json!(name)),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether a provider failure means the request
/// never reached the page (TS `runLive`'s settled
/// arm): the supervisor's rejection statuses,
/// which the Rust provider surfaces as their
/// status text.
fn rejected_before_page(error: &SandboxError) -> bool {
    let text = error.to_string();
    [
        "page browser failed: 400",
        "page browser failed: 404",
        "page browser failed: 422",
    ]
    .contains(&text.as_str())
}

/// Run one live command and confirm its answer
/// (TS `runLive`): a missing provider answers
/// detached, a refusal before the page is settled
/// with nothing done, and any other failure is
/// uncertain for `act` alone. The result is the
/// helper's payload object, confirmed by kind.
async fn run_live<P: SandboxProvider>(
    provider: &P,
    computer: &crate::computers::ComputerRef,
    request: &PageBrowserCommand,
    action_count: usize,
    context: &AdapterContext,
) -> Map<String, Value> {
    let failed = |error: String, settled: bool| {
        let mut payload = json!({ "ok": false, "error": error });
        if settled {
            payload["uncertain"] = json!(false);
        } else {
            payload["uncertain"] = json!(request.action == "act");
            payload["fallback"] = json!("computer_act");
        }
        payload.as_object().cloned().unwrap_or_default()
    };
    if context.signal.is_aborted() {
        return failed("aborted".to_owned(), false);
    }
    let result = provider
        .page_browser(computer, request.clone(), context)
        .await;
    let Some(result) = result else {
        return json!({
            "ok": false,
            "error": DETACHED_MESSAGE,
            "fallback": "computer_act",
            "uncertain": false,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
    };
    let payload = match result {
        Err(error) => return failed(error.to_string(), rejected_before_page(&error)),
        Ok(result) => result.payload,
    };
    let Some(object) = payload.as_object().cloned() else {
        return failed("Incomplete page browser response".to_owned(), false);
    };
    if bool_field(&object, "ok") {
        let unconfirmed = |message: &str| failed(message.to_owned(), false);
        if str_field(&object, "url").is_none() || str_field(&object, "title").is_none() {
            return unconfirmed("Incomplete page browser response");
        }
        if request.action == "snapshot"
            && (str_field(&object, "tree").is_none()
                || object.get("elements").is_none_or(|v| !v.is_array()))
        {
            return unconfirmed("Incomplete page snapshot");
        }
        if request.action == "act" {
            let completed = object.get("completed").and_then(Value::as_u64);
            if completed != Some(action_count as u64) || bool_field(&object, "uncertain") {
                return unconfirmed("Unconfirmed page actions");
            }
        }
    }
    object
}

fn live_error(live: &Map<String, Value>) -> String {
    str_field(live, "error")
        .unwrap_or(DETACHED_MESSAGE)
        .to_owned()
}

/// Navigate the computer's live browser and shape
/// the answer (TS `ComputerBrowserProvider.navigate`).
pub async fn navigate<P: SandboxProvider>(
    provider: &P,
    computer: &crate::computers::ComputerRef,
    url: &str,
    downloads: Option<&str>,
    context: &AdapterContext,
) -> Value {
    let live = run_live(
        provider,
        computer,
        &navigate_command(url, downloads),
        0,
        context,
    )
    .await;
    if !bool_field(&live, "ok") || str_field(&live, "fallback") == Some("computer_act") {
        let mut out = json!({
            "url": url,
            "title": "",
            "fallback": "computer_act",
            "error": live_error(&live),
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        out = with_page_notice(out, &live);
        return Value::Object(out);
    }
    let mut out = Map::new();
    out.insert(
        "url".to_owned(),
        json!(str_field(&live, "url").unwrap_or(url)),
    );
    out.insert(
        "title".to_owned(),
        json!(str_field(&live, "title").unwrap_or("")),
    );
    let page = match (str_field(&live, "tree"), live.get("elements")) {
        (Some(tree), Some(elements)) if elements.is_array() => {
            out.insert("tree".to_owned(), json!(tree));
            out.insert("elements".to_owned(), elements.clone());
            true
        }
        _ => false,
    };
    if page && bool_field(&live, "loading") {
        out.insert("loading".to_owned(), json!(true));
    }
    out = with_downloads(out, &live);
    out = with_page_notice(out, &live);
    Value::Object(out)
}

/// Snapshot the computer's live browser and shape
/// the answer (TS `ComputerBrowserProvider.snapshot`).
pub async fn snapshot<P: SandboxProvider>(
    provider: &P,
    computer: &crate::computers::ComputerRef,
    query: Option<&str>,
    downloads: Option<&str>,
    context: &AdapterContext,
) -> Value {
    let live = run_live(
        provider,
        computer,
        &snapshot_command(query, downloads),
        0,
        context,
    )
    .await;
    if !bool_field(&live, "ok") || str_field(&live, "fallback") == Some("computer_act") {
        let mut out = json!({
            "url": "",
            "title": "",
            "tree": "",
            "elements": [],
            "fallback": "computer_act",
            "error": live_error(&live),
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        out = with_downloads(out, &live);
        out = with_page_notice(out, &live);
        return Value::Object(out);
    }
    let elements = live
        .get("elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert(
        "url".to_owned(),
        json!(str_field(&live, "url").unwrap_or("")),
    );
    out.insert(
        "title".to_owned(),
        json!(str_field(&live, "title").unwrap_or("")),
    );
    out.insert(
        "tree".to_owned(),
        json!(
            str_field(&live, "tree")
                .map(str::to_owned)
                .unwrap_or_else(|| format_tree(&elements))
        ),
    );
    out.insert("elements".to_owned(), Value::Array(elements));
    if bool_field(&live, "loading") {
        out.insert("loading".to_owned(), json!(true));
    }
    out = with_downloads(out, &live);
    out = with_page_notice(out, &live);
    Value::Object(out)
}

/// Act on the computer's live browser and shape
/// the answer (TS `ComputerBrowserProvider.act`):
/// a settled refusal keeps its snapshot, an
/// unconfirmed failure keeps the page as left.
pub async fn act<P: SandboxProvider>(
    provider: &P,
    computer: &crate::computers::ComputerRef,
    actions: &[Value],
    downloads: Option<&str>,
    context: &AdapterContext,
) -> Value {
    let live = run_live(
        provider,
        computer,
        &act_command(actions, downloads),
        actions.len(),
        context,
    )
    .await;
    let elements = live.get("elements").and_then(Value::as_array).cloned();
    let completed = live
        .get("completed")
        .filter(|v| v.is_number())
        .cloned()
        .unwrap_or_else(|| json!(0));
    let settled_refusal = !bool_field(&live, "ok")
        && live.get("uncertain") == Some(&Value::Bool(false))
        && live.get("fallback").is_none();
    if settled_refusal {
        let mut out = Map::new();
        out.insert("ok".to_owned(), json!(false));
        out.insert("completed".to_owned(), completed.clone());
        out.insert("uncertain".to_owned(), json!(false));
        out.insert(
            "url".to_owned(),
            json!(str_field(&live, "url").unwrap_or("")),
        );
        out.insert(
            "title".to_owned(),
            json!(str_field(&live, "title").unwrap_or("")),
        );
        let tree = str_field(&live, "tree")
            .map(str::to_owned)
            .or_else(|| elements.as_ref().map(|elements| format_tree(elements)));
        if let Some(tree) = tree {
            out.insert("tree".to_owned(), json!(tree));
            if let Some(elements) = &elements {
                out.insert("elements".to_owned(), Value::Array(elements.clone()));
            }
        }
        out = with_downloads(out, &live);
        out.insert("error".to_owned(), json!(live_error(&live)));
        return Value::Object(out);
    }
    if !bool_field(&live, "ok") || str_field(&live, "fallback") == Some("computer_act") {
        let uncertain = live
            .get("uncertain")
            .cloned()
            .unwrap_or_else(|| json!(true));
        let mut out = Map::new();
        out.insert("ok".to_owned(), json!(false));
        out.insert("completed".to_owned(), completed.clone());
        out.insert("uncertain".to_owned(), uncertain);
        out.insert(
            "url".to_owned(),
            json!(str_field(&live, "url").unwrap_or("")),
        );
        out.insert(
            "title".to_owned(),
            json!(str_field(&live, "title").unwrap_or("")),
        );
        if let Some(elements) = &elements {
            out.insert(
                "tree".to_owned(),
                json!(
                    str_field(&live, "tree")
                        .map(str::to_owned)
                        .unwrap_or_else(|| format_tree(elements))
                ),
            );
            out.insert("elements".to_owned(), Value::Array(elements.clone()));
        }
        out = with_downloads(out, &live);
        out.insert("fallback".to_owned(), json!("computer_act"));
        out.insert("error".to_owned(), json!(live_error(&live)));
        out = with_page_notice(out, &live);
        return Value::Object(out);
    }
    let mut out = Map::new();
    out.insert("ok".to_owned(), json!(true));
    if live.get("completed").is_some() {
        out.insert("completed".to_owned(), completed.clone());
    } else {
        out.insert("completed".to_owned(), json!(actions.len()));
    }
    out.insert(
        "url".to_owned(),
        json!(str_field(&live, "url").unwrap_or("")),
    );
    out.insert(
        "title".to_owned(),
        json!(str_field(&live, "title").unwrap_or("")),
    );
    let tree = str_field(&live, "tree")
        .map(str::to_owned)
        .or_else(|| elements.as_ref().map(|elements| format_tree(elements)));
    if let Some(tree) = tree {
        out.insert("tree".to_owned(), json!(tree));
    }
    if let Some(elements) = elements {
        out.insert("elements".to_owned(), Value::Array(elements));
    }
    if bool_field(&live, "loading") {
        out.insert("loading".to_owned(), json!(true));
    }
    out = with_downloads(out, &live);
    out = with_page_notice(out, &live);
    Value::Object(out)
}
