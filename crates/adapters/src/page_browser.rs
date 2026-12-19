//! The page browser's typed surface (TOOL-19):
//! the browser tools' action grammar and result
//! parse (TS `browser/browser-tools.ts`), the live
//! provider shaping (TS `ComputerBrowserProvider`
//! in `computers/screens/computer-browser.ts`), and
//! the purchase approval the gate attaches to a
//! call (TS `payments/purchase-gate.ts`). The live
//! browser itself answers through the supervisor
//! route; this module owns the shapes on the way
//! to and from it.

use serde_json::{Map, Value, json};

use crate::computers::PageBrowserCommand;

/// Most actions one `browser_act` call takes (TS
/// `MAX_ACTIONS_PER_CALL`).
pub const MAX_ACTIONS_PER_CALL: usize = 24;
/// Most files one upload step takes (TS
/// `MAX_BROWSER_UPLOAD_FILES`).
pub const MAX_BROWSER_UPLOAD_FILES: usize = 10;
/// The live helper is not attached to this
/// computer's browser.
pub const DETACHED_MESSAGE: &str = "Page browser is not attached to this computer's Chrome.";
/// The routed provider has no page browser.
pub const UNAVAILABLE_MESSAGE: &str = "Page browser unavailable on this computer.";
/// What a timed-out live command reports.
pub const PAGE_BROWSER_TIMED_OUT: &str = "Page browser timed out";

/// One field of a card (TS `PURCHASE_CARD_FIELDS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardField {
    Number,
    Expiry,
    Cvc,
    PostalCode,
}

impl CardField {
    pub fn name(self) -> &'static str {
        match self {
            CardField::Number => "number",
            CardField::Expiry => "expiry",
            CardField::Cvc => "cvc",
            CardField::PostalCode => "postal_code",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "number" => Some(CardField::Number),
            "expiry" => Some(CardField::Expiry),
            "cvc" => Some(CardField::Cvc),
            "postal_code" => Some(CardField::PostalCode),
            _ => None,
        }
    }
}

/// The checkout's origin for a saved-card fill
/// (TS `cardFillSite`): a parseable URL gives its
/// origin, anything else stands as written.
pub fn card_fill_site(value: &Value) -> String {
    let text = value.as_str().unwrap_or("").trim();
    match reqwest::Url::parse(text) {
        Ok(url) => url.origin().ascii_serialization(),
        Err(_) => text.to_owned(),
    }
}

/// One order line of an approved purchase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurchaseItem {
    pub name: String,
    pub amount: String,
}

/// An approved purchase attached to a call (TS
/// `PurchaseApproval`): the click steps it stamps,
/// its site, label and amount.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurchaseApproval {
    pub steps: Vec<usize>,
    pub site: String,
    pub label: String,
    pub amount: String,
    /// `"button"` or `"page"`: which amount is meant.
    pub amount_source: &'static str,
    pub total: Option<String>,
    pub items: Vec<PurchaseItem>,
}

/// Characters a page uses to make one string read
/// as another (TS `INVISIBLE`): zero-width,
/// bidirectional and tag characters.
fn invisible(c: char) -> bool {
    let point = c as u32;
    (0xE0000..=0xE007F).contains(&point)
        || (0x200B..=0x200F).contains(&point)
        || (0x202A..=0x202E).contains(&point)
        || (0x2060..=0x2064).contains(&point)
        || (0x2066..=0x2069).contains(&point)
        || point == 0xFEFF
}

/// Page text as the purchase card reads it (TS
/// `pageText`): invisible characters removed,
/// whitespace collapsed, cut to `max` characters.
fn page_text(text: &str, max: usize) -> String {
    let mut collapsed = String::new();
    let mut pending_space = false;
    for c in text.chars() {
        if invisible(c) {
            continue;
        }
        if c.is_whitespace() {
            pending_space = !collapsed.is_empty();
            continue;
        }
        if pending_space {
            collapsed.push(' ');
            pending_space = false;
        }
        collapsed.push(c);
    }
    collapsed.chars().take(max).collect()
}

/// The card's own row labels (TS `CARD_LABEL`):
/// the label word, then a word boundary.
fn card_label(name: &str) -> bool {
    let lowered = page_text(name, 80).to_lowercase();
    let word_end = |label: &str| match lowered.strip_prefix(label) {
        Some(rest) => {
            rest.is_empty()
                || !rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    };
    word_end("button")
        || word_end("on the button")
        || word_end("amount on the button")
        || word_end("total")
}

/// Order lines as an approval holds them (TS
/// `withItems`): at most 30, control characters as
/// spaces, the card's own labels left out, empty
/// lines dropped.
fn purchase_items(value: Option<&Value>) -> Vec<PurchaseItem> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let plain = |text: &str| -> String {
        text.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    };
    items
        .iter()
        .take(30)
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?;
            let amount = item.get("amount")?.as_str()?;
            if card_label(name) {
                return None;
            }
            let line = PurchaseItem {
                name: page_text(&plain(name), 80),
                amount: page_text(&plain(amount), 40),
            };
            (!line.name.is_empty() && !line.amount.is_empty()).then_some(line)
        })
        .collect()
}

/// Whether a site string fits the approval's
/// shape (TS `SITE`).
fn valid_site(site: &str) -> bool {
    site.chars().count() <= 253
        && site
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']' | ':' | '-'))
}

/// An approved purchase as the call carries it
/// (TS `purchaseApprovalOf`), or none when the
/// value is not one.
pub fn purchase_approval_of(value: Option<&Value>) -> Option<PurchaseApproval> {
    let value = value?;
    let object = value.as_object()?;
    let steps = object.get("steps")?.as_array()?;
    if steps
        .iter()
        .any(|step| step.as_u64().is_none_or(|n| n >= 24) || step.as_i64().is_none_or(|n| n < 0))
    {
        return None;
    }
    let site = object.get("site")?.as_str()?;
    if !valid_site(site) {
        return None;
    }
    let label = object.get("label")?.as_str()?;
    let amount = object.get("amount")?.as_str()?;
    let total = object
        .get("total")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    Some(PurchaseApproval {
        steps: steps
            .iter()
            .map(|s| s.as_u64().unwrap_or(0) as usize)
            .collect(),
        site: site.to_owned(),
        label: label.to_owned(),
        amount: amount.to_owned(),
        amount_source: if object.get("amountSource").and_then(Value::as_str) == Some("button") {
            "button"
        } else {
            "page"
        },
        total,
        items: purchase_items(object.get("items")),
    })
}

/// The action kinds `browser_act` takes, as its
/// tool schema lists them (TS `BROWSER_ACT_KINDS`).
pub const BROWSER_ACT_KINDS: [&str; 8] = [
    "click",
    "fill",
    "type",
    "upload",
    "fill_secret",
    "fill_card",
    "fill_pay_token",
    "fill_code",
];

/// One parsed `browser_act` step (TS
/// `BrowserActInput`): the model's steps, before
/// any saved value is resolved into them.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserActInput {
    Click {
        reference: String,
    },
    Fill {
        reference: String,
        text: String,
    },
    Type {
        reference: String,
        text: String,
    },
    Upload {
        reference: String,
        paths: Vec<String>,
    },
    FillSecret {
        reference: String,
        secret: String,
        field: String,
    },
    FillCard {
        reference: Option<String>,
        field: CardField,
        target: CardFillTarget,
    },
    FillPayToken {
        purchase: String,
    },
    FillCode {
        reference: String,
        secret: Option<String>,
    },
}

/// Where a `fill_card` step's card comes from:
/// an approved purchase, or a saved card on the
/// checkout site the person approved.
#[derive(Clone, Debug, PartialEq)]
pub enum CardFillTarget {
    Purchase { purchase: String },
    SavedCard { card: String, site: String },
}

fn trimmed_field(action: &Map<String, Value>, name: &str) -> String {
    action
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// JS `String(value ?? "")` for the fields TS
/// coerces before trimming (kind, purchase, ref,
/// a login's secret name).
fn coerced_field(action: &Map<String, Value>, name: &str) -> String {
    match action.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(_) => "[object Object]".to_owned(),
    }
}

/// Parse the model's `actions` (TS
/// `parseBrowserActions`): each failure is the
/// call's own mistake, settled before anything
/// runs, so the error text is the tool's answer.
pub fn parse_browser_actions(value: Option<&Value>) -> Result<Vec<BrowserActInput>, String> {
    let Some(Value::Array(raw)) = value else {
        return Err("browser_act requires at least one action".to_owned());
    };
    if raw.is_empty() {
        return Err("browser_act requires at least one action".to_owned());
    }
    if raw.len() > MAX_ACTIONS_PER_CALL {
        return Err(format!(
            "browser_act accepts at most {MAX_ACTIONS_PER_CALL} actions but got {}; none ran. Send the first {MAX_ACTIONS_PER_CALL} or fewer now, then the rest in a separate call.",
            raw.len()
        ));
    }
    let mut steps = Vec::with_capacity(raw.len());
    for (index, step) in raw.iter().enumerate() {
        let Some(action) = step.as_object() else {
            return Err(format!("browser_act action {index} must be an object"));
        };
        let kind = coerced_field(action, "kind");
        if !BROWSER_ACT_KINDS.contains(&kind.as_str()) {
            return Err(format!(
                "browser_act action {index} needs kind: {}",
                BROWSER_ACT_KINDS.join(", ")
            ));
        }
        let reference = coerced_field(action, "ref").trim().to_owned();
        match kind.as_str() {
            "fill_pay_token" => {
                let purchase = coerced_field(action, "purchase").trim().to_owned();
                if purchase.is_empty() {
                    return Err(
                        "browser_act fill_pay_token needs purchase: the id of an approved purchase"
                            .to_owned(),
                    );
                }
                steps.push(BrowserActInput::FillPayToken { purchase });
            }
            "fill_card" => {
                let purchase = coerced_field(action, "purchase").trim().to_owned();
                let card = trimmed_field(action, "card");
                if purchase.is_empty() == card.is_empty() {
                    return Err(
                        "browser_act fill_card needs purchase: the id of an approved purchase, or card: the name of a saved card"
                            .to_owned(),
                    );
                }
                let field_name = action.get("field").and_then(Value::as_str).unwrap_or("");
                let Some(field) = CardField::parse(field_name) else {
                    return Err(format!(
                        "browser_act fill_card needs field: {}",
                        ["number", "expiry", "cvc", "postal_code"]
                            .iter()
                            .map(|name| format!("\"{name}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                };
                let target = if !purchase.is_empty() {
                    CardFillTarget::Purchase { purchase }
                } else {
                    CardFillTarget::SavedCard {
                        card,
                        site: card_fill_site(action.get("site").unwrap_or(&Value::Null)),
                    }
                };
                steps.push(BrowserActInput::FillCard {
                    reference: (!reference.is_empty()).then_some(reference),
                    field,
                    target,
                });
            }
            "fill_code" => {
                if reference.is_empty() {
                    return Err(format!("browser_act action {index} requires ref"));
                }
                let secret = trimmed_field(action, "secret");
                steps.push(BrowserActInput::FillCode {
                    reference,
                    secret: (!secret.is_empty()).then_some(secret),
                });
            }
            "upload" => {
                if reference.is_empty() {
                    return Err(format!("browser_act action {index} requires ref"));
                }
                let paths: Vec<String> = action
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|paths| {
                        paths
                            .iter()
                            .map(|path| path.as_str().unwrap_or("").trim().to_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                if paths.is_empty() || paths.iter().any(String::is_empty) {
                    return Err(
                        "browser_act upload requires paths: one or more file paths".to_owned()
                    );
                }
                if paths.len() > MAX_BROWSER_UPLOAD_FILES {
                    return Err(format!(
                        "browser_act upload accepts at most {MAX_BROWSER_UPLOAD_FILES} files"
                    ));
                }
                steps.push(BrowserActInput::Upload { reference, paths });
            }
            "fill_secret" => {
                if reference.is_empty() {
                    return Err(format!("browser_act action {index} requires ref"));
                }
                let secret = coerced_field(action, "secret").trim().to_owned();
                let field = trimmed_field(action, "field");
                if secret.is_empty() {
                    return Err(
                        "browser_act fill_secret needs secret: the name of a login saved with request_secret"
                            .to_owned(),
                    );
                }
                if field.is_empty() {
                    return Err(
                        "browser_act fill_secret needs field: the label of one of the login's fields"
                            .to_owned(),
                    );
                }
                steps.push(BrowserActInput::FillSecret {
                    reference,
                    secret,
                    field,
                });
            }
            "fill" | "type" => {
                if reference.is_empty() {
                    return Err(format!("browser_act action {index} requires ref"));
                }
                let Some(text) = action.get("text").and_then(Value::as_str) else {
                    let hint = if action.get("secret").is_none() && action.get("field").is_none() {
                        ""
                    } else {
                        "; for a saved login use kind \"fill_secret\""
                    };
                    return Err(format!("browser_act {kind} requires text{hint}"));
                };
                let text = text.to_owned();
                steps.push(if kind == "fill" {
                    BrowserActInput::Fill { reference, text }
                } else {
                    BrowserActInput::Type { reference, text }
                });
            }
            _ => {
                if reference.is_empty() {
                    return Err(format!("browser_act action {index} requires ref"));
                }
                steps.push(BrowserActInput::Click { reference });
            }
        }
    }
    Ok(steps)
}

/// An approved purchase stamped on its click
/// step (TS `browserActFromTool`'s approved
/// rewrite): the helper may press it only as the
/// person approved.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovedClick {
    pub site: String,
    pub label: String,
    pub amount: String,
    pub total: String,
}

/// One step as the live browser takes it (TS
/// `BrowserActStep`): saved values already
/// resolved into `fill` steps, uploads already
/// mapped to computer paths.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserWireStep {
    Click {
        reference: String,
        approved: Option<ApprovedClick>,
    },
    Fill {
        reference: Option<String>,
        text: String,
        origin: Option<String>,
        field: Option<String>,
        card_field: Option<CardField>,
    },
    Type {
        reference: String,
        text: String,
    },
    Upload {
        reference: String,
        paths: Vec<String>,
        roots: Option<Vec<String>>,
    },
    PayToken {
        text: String,
        origin: String,
        merchant_account_id: String,
    },
}

impl BrowserWireStep {
    /// The step as one JSON object for the
    /// supervisor route.
    pub fn to_value(&self) -> Value {
        match self {
            BrowserWireStep::Click {
                reference,
                approved,
            } => {
                let mut step = json!({ "kind": "click", "ref": reference });
                if let Some(approved) = approved {
                    step["approved"] = json!(true);
                    step["site"] = json!(approved.site);
                    step["label"] = json!(approved.label);
                    step["amount"] = json!(approved.amount);
                    step["total"] = json!(approved.total);
                }
                step
            }
            BrowserWireStep::Fill {
                reference,
                text,
                origin,
                field,
                card_field,
            } => {
                let mut step = json!({ "kind": "fill", "text": text });
                if let Some(reference) = reference {
                    step["ref"] = json!(reference);
                }
                if let Some(origin) = origin {
                    step["origin"] = json!(origin);
                }
                if let Some(field) = field {
                    step["field"] = json!(field);
                }
                if let Some(card_field) = card_field {
                    step["cardField"] = json!(card_field.name());
                }
                step
            }
            BrowserWireStep::Type { reference, text } => {
                json!({ "kind": "type", "ref": reference, "text": text })
            }
            BrowserWireStep::Upload {
                reference,
                paths,
                roots,
            } => {
                let mut step = json!({ "kind": "upload", "ref": reference, "paths": paths });
                if let Some(roots) = roots {
                    step["roots"] = json!(roots);
                }
                step
            }
            BrowserWireStep::PayToken {
                text,
                origin,
                merchant_account_id,
            } => json!({
                "kind": "pay_token",
                "text": text,
                "origin": origin,
                "merchantAccountId": merchant_account_id,
            }),
        }
    }
}

fn command(action: &str, payload: Value) -> PageBrowserCommand {
    PageBrowserCommand {
        action: action.to_owned(),
        payload,
    }
}

/// The navigate command for the live browser.
pub fn navigate_command(url: &str, downloads: Option<&str>) -> PageBrowserCommand {
    let mut payload = json!({ "url": url });
    if let Some(folder) = downloads {
        payload["downloads"] = json!(folder);
    }
    command("navigate", payload)
}

/// The snapshot command for the live browser.
pub fn snapshot_command(query: Option<&str>, downloads: Option<&str>) -> PageBrowserCommand {
    let mut payload = json!({});
    if let Some(query) = query {
        payload["query"] = json!(query);
    }
    if let Some(folder) = downloads {
        payload["downloads"] = json!(folder);
    }
    command("snapshot", payload)
}

/// The act command for the live browser.
pub fn act_command(actions: &[Value], downloads: Option<&str>) -> PageBrowserCommand {
    let mut payload = json!({ "actions": actions });
    if let Some(folder) = downloads {
        payload["downloads"] = json!(folder);
    }
    command("act", payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_browser_live::format_tree;

    #[test]
    fn parse_refuses_without_actions() {
        assert_eq!(
            parse_browser_actions(None).unwrap_err(),
            "browser_act requires at least one action"
        );
        assert_eq!(
            parse_browser_actions(Some(&json!([]))).unwrap_err(),
            "browser_act requires at least one action"
        );
    }

    #[test]
    fn parse_names_the_kinds() {
        let error =
            parse_browser_actions(Some(&json!([{ "kind": "hover", "ref": "e1" }]))).unwrap_err();
        assert!(
            error.contains("click, fill, type, upload, fill_secret"),
            "{error}"
        );
    }

    #[test]
    fn parse_reads_each_kind() {
        let steps = parse_browser_actions(Some(&json!([
            { "kind": "click", "ref": "e1" },
            { "kind": "fill", "ref": "e2", "text": "hi" },
            { "kind": "upload", "ref": "e3", "paths": ["a.txt"] },
            { "kind": "fill_secret", "ref": "e4", "secret": "Mail", "field": "Password" },
            { "kind": "fill_card", "card": "Visa", "site": "https://shop.example/pay?x=1", "field": "cvc" },
            { "kind": "fill_code", "ref": "e5" },
            { "kind": "fill_pay_token", "purchase": "pur_1" },
        ])))
        .unwrap();
        assert_eq!(steps.len(), 7);
        assert!(matches!(steps[0], BrowserActInput::Click { .. }));
        match &steps[4] {
            BrowserActInput::FillCard {
                field,
                target: CardFillTarget::SavedCard { site, .. },
                ..
            } => {
                assert_eq!(*field, CardField::Cvc);
                assert_eq!(site, "https://shop.example");
            }
            other => panic!("unexpected step {other:?}"),
        }
    }

    #[test]
    fn parse_refuses_fill_card_with_both_targets() {
        let error = parse_browser_actions(Some(&json!([
            { "kind": "fill_card", "purchase": "p1", "card": "Visa", "field": "number" }
        ])))
        .unwrap_err();
        assert!(error.contains("needs purchase"), "{error}");
    }

    #[test]
    fn approval_sanitizes_items() {
        let approval = purchase_approval_of(Some(&json!({
            "steps": [0, 2],
            "site": "shop.example",
            "label": "Pay",
            "amount": "3.00",
            "amountSource": "button",
            "items": [
                { "name": "Total due", "amount": "3.00" },
                { "name": "  Shoes  ", "amount": "3.00" },
                { "name": "", "amount": "1.00" }
            ]
        })))
        .unwrap();
        assert_eq!(approval.steps, vec![0, 2]);
        assert_eq!(approval.amount_source, "button");
        assert_eq!(approval.items.len(), 1);
        assert_eq!(approval.items[0].name, "Shoes");
    }

    #[test]
    fn approval_refuses_bad_steps() {
        assert!(
            purchase_approval_of(Some(&json!({
                "steps": [24], "site": "shop.example", "label": "Pay", "amount": "3.00"
            })))
            .is_none()
        );
    }

    #[test]
    fn tree_lists_controls() {
        let elements = json!([
            { "ref": "e1", "role": "textbox", "name": "Email", "value": "a@b.c" },
            { "ref": "e2", "role": "button", "name": "Send" }
        ]);
        let tree = format_tree(elements.as_array().unwrap());
        assert!(
            tree.contains("- textbox \"Email\" [e1] value=\"a@b.c\""),
            "{tree}"
        );
        assert!(tree.contains("- button \"Send\" [e2]"), "{tree}");
        assert_eq!(format_tree(&[]), "(no interactive elements)");
    }
}
