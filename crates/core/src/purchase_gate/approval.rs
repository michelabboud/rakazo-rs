//! What a person approves for a click that pays
//! (BIL-18 A4/A5): the stored approval shape, page
//! text made safe to show (invisibles out, spaces
//! joined, cut by characters), and order lines whose
//! names cannot pose as the card's own rows. TS root:
//! `packages/adapters/src/payments/purchase-gate.ts`.

use serde_json::Value;

/// The tools a click that pays can go through.
pub const PURCHASE_CHECKED_TOOLS: [&str; 2] = ["browser_act", "computer_act"];

/// The purchase a person approves: carried in the
/// persisted request, so a replay presses exactly
/// the clicks approved, on the site approved.
/// `steps` are indexes into the call's actions, none
/// for a screen click or key. `label` and `amount`
/// are the page's own text.
#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseApproval {
    pub steps: Vec<i64>,
    pub site: String,
    pub label: String,
    pub amount: String,
    /// Whether the amount is the one the button names
    /// or the total the page shows.
    pub amount_source: AmountSource,
    /// The page's total beside a button that names
    /// its own amount, when the page shows one.
    pub total: Option<String>,
    /// The order lines the page lists above its
    /// total, as page text; none when it lists none.
    pub items: Vec<PurchaseItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmountSource {
    Button,
    Page,
}

/// One order line as the page lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseItem {
    pub name: String,
    pub amount: String,
}

/// Page text as shown: invisible and direction
/// characters removed, runs of whitespace joined to
/// one space, trimmed, cut to at most `max`
/// characters.
pub fn page_text(text: &str, max: usize) -> String {
    let mut joined = String::new();
    let mut last_space = false;
    for c in text.chars() {
        if is_invisible(c) {
            continue;
        }
        if c.is_whitespace() {
            if !last_space && !joined.is_empty() {
                joined.push(' ');
                last_space = true;
            }
        } else {
            joined.push(c);
            last_space = false;
        }
    }
    joined.trim().chars().take(max).collect()
}

fn is_invisible(c: char) -> bool {
    let cp = c as u32;
    (0xE0000..=0xE007F).contains(&cp)
        || (0x200B..=0x200F).contains(&cp)
        || (0x202A..=0x202E).contains(&cp)
        || (0x2066..=0x2069).contains(&cp)
        || cp == 0xFEFF
}

/// The card's own row labels: a page line named like
/// one reads as the card's, not the page's.
fn is_card_label(name: &str) -> bool {
    let text = page_text(name, 80).to_lowercase();
    text == "button"
        || text == "amount on the button"
        || text == "on the button"
        || text == "total"
        || text.starts_with("button ")
        || text.starts_with("button:")
        || text.starts_with("amount on the button ")
        || text.starts_with("on the button ")
        || text.starts_with("total ")
        || text.starts_with("total:")
}

/// Order lines as the card shows them: page text, cut
/// short, at most 30. Anything else is dropped.
pub fn with_items(
    value: Option<&Value>,
    shown: &dyn Fn(&str, usize) -> String,
) -> Vec<PurchaseItem> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items.iter().take(30) {
        let Some(record) = item.as_object() else {
            continue;
        };
        let (Some(name), Some(amount)) = (
            record.get("name").and_then(Value::as_str),
            record.get("amount").and_then(Value::as_str),
        ) else {
            continue;
        };
        if is_card_label(name) {
            continue;
        }
        // Control characters are page noise, not
        // words: they read as spaces.
        let plain = |text: &str| -> String {
            text.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        };
        let line = PurchaseItem {
            name: shown(&plain(name), 80),
            amount: shown(&plain(amount), 40),
        };
        if !line.name.is_empty() && !line.amount.is_empty() {
            out.push(line);
        }
    }
    out
}

fn site_ok(site: &str) -> bool {
    site.len() <= 253
        && site
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '[' | ']' | ':' | '-'))
}

/// A purchase approval as the persisted request holds
/// it, or nothing when it is not one (A5).
pub fn purchase_approval_of(value: Option<&Value>) -> Option<PurchaseApproval> {
    let record = value?.as_object()?;
    let steps = record.get("steps")?.as_array()?;
    if !steps
        .iter()
        .all(|s| s.as_i64().is_some_and(|n| (0..24).contains(&n)))
    {
        return None;
    }
    let site = record.get("site")?.as_str()?;
    if !site_ok(site) {
        return None;
    }
    let label = record.get("label")?.as_str()?;
    let amount = record.get("amount")?.as_str()?;
    Some(PurchaseApproval {
        steps: steps.iter().map(|s| s.as_i64().unwrap()).collect(),
        site: site.to_owned(),
        label: label.to_owned(),
        amount: amount.to_owned(),
        amount_source: if record.get("amountSource").and_then(Value::as_str) == Some("button") {
            AmountSource::Button
        } else {
            AmountSource::Page
        },
        total: record
            .get("total")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        items: with_items(record.get("items"), &page_text),
    })
}

impl PurchaseApproval {
    /// The approval as the persisted request carries
    /// it (optionals present only when set).
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("steps".to_owned(), Value::Array(
            self.steps.iter().map(|s| Value::from(*s)).collect(),
        ));
        object.insert("site".to_owned(), Value::String(self.site.clone()));
        object.insert("label".to_owned(), Value::String(self.label.clone()));
        object.insert("amount".to_owned(), Value::String(self.amount.clone()));
        object.insert(
            "amountSource".to_owned(),
            Value::String(
                match self.amount_source {
                    AmountSource::Button => "button",
                    AmountSource::Page => "page",
                }
                .to_owned(),
            ),
        );
        if let Some(total) = &self.total {
            object.insert("total".to_owned(), Value::String(total.clone()));
        }
        if !self.items.is_empty() {
            object.insert(
                "items".to_owned(),
                Value::Array(
                    self.items
                        .iter()
                        .map(|item| {
                            serde_json::json!({
                                "name": item.name,
                                "amount": item.amount,
                            })
                        })
                        .collect(),
                ),
            );
        }
        Value::Object(object)
    }
}
