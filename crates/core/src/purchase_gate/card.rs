//! The card for a purchase click (BIL-18 A6): once
//! only, the title, the receipt (at most 8 lines, the
//! rest counted), and the closing sentence saying
//! the bot has not checked the page's words.

use super::approval::{AmountSource, PurchaseApproval};

/// The order lines listed above the total, as the
/// card shows them.
pub const MAX_ITEMS: usize = 30;
/// Lines the card lists; a longer order shows one
/// fewer and how many more there are.
pub const CARD_ITEMS: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseMore {
    pub count: usize,
    pub at_least: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseReceipt {
    pub button: Option<String>,
    pub items: Vec<super::approval::PurchaseItem>,
    pub more: Option<PurchaseMore>,
    pub amount: Option<String>,
    pub amount_source: AmountSource,
    pub total: Option<String>,
}

/// The card summary for a purchase approval.
#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseCard {
    pub once_only: bool,
    pub title: String,
    pub receipt: PurchaseReceipt,
    pub lines: Vec<String>,
}

/// A name in a card title: one line, Markdown escaped.
pub fn card_name(value: &str) -> String {
    let single: String = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for c in single.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '~' | '|') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `purchaseCardSummary`: the card for a purchase.
pub fn purchase_card(purchase: &PurchaseApproval) -> PurchaseCard {
    let items = &purchase.items;
    let listed: Vec<super::approval::PurchaseItem> = if items.len() > CARD_ITEMS {
        items[..CARD_ITEMS - 1].to_vec()
    } else {
        items.clone()
    };
    let more = items.len() > listed.len();
    let total_shown = purchase
        .total
        .as_ref()
        .filter(|total| **total != purchase.amount);
    let mut lines: Vec<String> = Vec::new();
    if !purchase.label.is_empty() {
        lines.push(format!("Button: \"{}\"", purchase.label));
    }
    for item in &listed {
        lines.push(format!("{}: {}", item.name, item.amount));
    }
    if more {
        let suffix = if items.len() < MAX_ITEMS { "" } else { "+" };
        lines.push(format!(
            "and {}{suffix} more",
            items.len() - listed.len()
        ));
    }
    if !purchase.amount.is_empty() {
        let which = match purchase.amount_source {
            AmountSource::Button => "Amount on the button",
            AmountSource::Page => "Total on the page",
        };
        lines.push(format!("{which}: {}", purchase.amount));
    }
    if let Some(total) = total_shown {
        lines.push(format!("Total on the page: {total}"));
    }
    lines.push(
        if items.is_empty() {
            "The button label and total are read from the page. The bot has not checked them."
        } else {
            "The button label, items and total are read from the page. The bot has not checked them."
        }
        .to_owned(),
    );
    PurchaseCard {
        once_only: true,
        title: if purchase.site.is_empty() {
            "Complete a payment on this page?".to_owned()
        } else {
            format!("Pay on {}?", card_name(&purchase.site))
        },
        receipt: PurchaseReceipt {
            button: (!purchase.label.is_empty()).then(|| purchase.label.clone()),
            more: more.then(|| PurchaseMore {
                count: items.len() - listed.len(),
                at_least: items.len() >= MAX_ITEMS,
            }),
            items: listed,
            amount: (!purchase.amount.is_empty()).then(|| purchase.amount.clone()),
            amount_source: purchase.amount_source,
            total: total_shown.cloned(),
        },
        lines,
    }
}
