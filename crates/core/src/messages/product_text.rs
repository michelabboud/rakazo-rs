//! TS `productTextLines` (moved from the worker mirror,
//! ORG-31 step 5): one flattened line per product item.

use serde_json::Value;

fn strip_directional_controls(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !matches!(*c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

fn flat_product_text(value: Option<&str>) -> Option<String> {
    let flat = value.map(|v| {
        strip_directional_controls(v)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })?;
    if flat.is_empty() { None } else { Some(flat) }
}

/// One line per item: title, variant, price and stock,
/// store and link, each flattened and omitted when empty.
pub fn product_text_lines(block: &Value) -> Vec<String> {
    let Some(items) = block.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for item in items {
        let Some(title) = flat_product_text(item.get("title").and_then(Value::as_str)) else {
            continue;
        };
        let variant = flat_product_text(item.get("variant").and_then(Value::as_str));
        let price = flat_product_text(item.get("price").and_then(Value::as_str));
        let out_of_stock = item.get("inStock").and_then(Value::as_bool) == Some(false);
        let details: Vec<&str> = [
            price.as_deref().unwrap_or(""),
            if out_of_stock { "out of stock" } else { "" },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let store = flat_product_text(item.get("store").and_then(Value::as_str));
        let href = flat_product_text(item.get("href").and_then(Value::as_str));
        let mut line = title;
        if let Some(variant) = variant {
            line.push_str(&format!(" ({variant})"));
        }
        if !details.is_empty() {
            line.push_str(&format!(": {}", details.join(", ")));
        }
        if let Some(store) = store {
            line.push_str(&format!(" ({store})"));
        }
        if let Some(href) = href {
            line.push_str(&format!(" ({href})"));
        }
        lines.push(line);
    }
    lines
}
