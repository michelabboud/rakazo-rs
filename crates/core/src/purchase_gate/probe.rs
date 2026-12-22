//! What a page tool call asks the browser about
//! (BIL-18 A1): its clicks, or a click or key on the
//! screen — with the press counting, the "unplaced"
//! after the page may have changed, and "unchecked"
//! after a focus that opens an address. TS root:
//! `purchaseProbe` in purchase-gate.ts.

use serde_json::Value;

/// One browser step as the probe reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeStep {
    pub kind: String,
    pub ref_: Option<String>,
}

/// A point on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbePoint {
    pub x: i64,
    pub y: i64,
}

/// What to ask the page browser.
#[derive(Clone, Debug, PartialEq)]
pub enum PurchaseProbe {
    /// `browser_act`: steps with kind and ref, when
    /// at least one is a click.
    Browser {
        actions: Vec<ProbeStep>,
        presses: usize,
        acts: usize,
    },
    /// `computer_act`: points of left clicks,
    /// presses and releases, and whether a key or
    /// typed text submits.
    Desktop {
        enter: bool,
        points: Vec<ProbePoint>,
        unplaced: bool,
        unchecked: bool,
        presses: usize,
        acts: usize,
    },
}

const SUBMITTING_KEYS: [&str; 7] = [
    "return", "kp_enter", "enter", "iso_enter", "linefeed", "space", "kp_space",
];

fn submitting(part: &str) -> bool {
    let trimmed = part.trim().to_lowercase();
    SUBMITTING_KEYS.contains(&trimmed.as_str())
}

fn step_kind(step: &Value) -> String {
    step.get("kind")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
        .to_owned()
}

fn own_point(step: &Value) -> Option<ProbePoint> {
    let x = step.get("x")?.as_f64()?;
    let y = step.get("y")?.as_f64()?;
    Some(ProbePoint {
        x: x.round() as i64,
        y: y.round() as i64,
    })
}

/// `purchaseProbe(name, args)`: nothing when the call
/// cannot press anything.
pub fn purchase_probe(name: &str, args: &Value) -> Option<PurchaseProbe> {
    let actions: Vec<Value> = args
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if name == "browser_act" {
        let steps: Vec<ProbeStep> = actions
            .iter()
            .map(|raw| {
                let record = raw.as_object();
                ProbeStep {
                    kind: record
                        .and_then(|r| r.get("kind"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    ref_: record
                        .and_then(|r| r.get("ref"))
                        .filter(|v| !v.is_null())
                        .map(|v| match v {
                            Value::String(text) => text.trim().to_owned(),
                            other => other.to_string(),
                        }),
                }
            })
            .collect();
        let presses = steps.iter().filter(|s| s.kind == "click").count();
        let acts = steps.len();
        return (presses > 0).then_some(PurchaseProbe::Browser {
            actions: steps,
            presses,
            acts,
        });
    }
    let mut points: Vec<ProbePoint> = Vec::new();
    let mut enter = false;
    // A spot is judged on the page as it is now. Once
    // a click, key, typing, wait or scroll has run in
    // the batch the page may have changed, so a later
    // click cannot be placed; an `up` is checked
    // where the pointer is and at its own spot.
    let mut disturbed = false;
    let mut unplaced = false;
    // A focus that opens a URL brings up a page this
    // check cannot see beforehand: a click or key
    // after it asks whatever the page looks like now,
    // even when no tab is showing yet.
    let mut opened = false;
    let mut unchecked = false;
    // Clicks, presses, releases and submitting keys:
    // each one may answer a dialog or press the page.
    let mut presses = 0usize;
    // Every step but a pointer move: any of them
    // (Escape, a scroll, typing) may close a dialog
    // first.
    let mut acts = 0usize;
    let mut pointer: Option<ProbePoint> = None;
    for raw in &actions {
        let kind = step_kind(raw);
        let own = own_point(raw);
        if kind != "move" {
            acts += 1;
        }
        if kind == "move" {
            pointer = own.or(pointer);
        } else if ["click", "down", "up"].contains(&kind.as_str())
            && raw.get("button").and_then(Value::as_str) == Some("right")
        {
            // A right-click opens a menu and presses
            // nothing, but the page may change under
            // later presses.
            disturbed = true;
        } else if ["click", "down", "up"].contains(&kind.as_str()) {
            presses += if raw.get("double").and_then(Value::as_bool) == Some(true) {
                2
            } else {
                1
            };
            if opened {
                unchecked = true;
            }
            // The main screen releases where the
            // pointer is; an extra display moves to
            // the up's own spot first.
            let mut spots: Vec<Option<ProbePoint>> = Vec::new();
            if kind == "up" {
                spots.push(pointer);
                if own.is_some() {
                    spots.push(own);
                }
            } else {
                spots.push(own);
            }
            if kind != "up" {
                pointer = own.or(pointer);
            }
            for at in spots {
                if at.is_none() || disturbed || points.len() >= 24 {
                    unplaced = true;
                } else if let Some(at) = at {
                    points.push(at);
                }
            }
            disturbed = true;
        } else {
            disturbed = true;
            if kind == "scroll" {
                pointer = own.or(pointer);
            }
            if kind == "key" {
                // Any part of the key, or any modifier,
                // may be the one that submits: "a" with
                // modifier "Return" presses Enter too.
                let key = raw
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut parts: Vec<String> =
                    key.split('+').map(str::to_owned).collect();
                if let Some(modifiers) = raw.get("modifiers").and_then(Value::as_array) {
                    parts.extend(modifiers.iter().map(|m| match m {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    }));
                }
                if parts.iter().any(|part| submitting(part)) {
                    presses += 1;
                    enter = true;
                    if opened {
                        unchecked = true;
                    }
                }
            } else if kind == "type" {
                let text = raw
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.contains(['\r', '\n']) || (!text.is_empty() && text.trim().is_empty()) {
                    // A line break submits; text that is
                    // only spaces presses a focused
                    // button, once per character.
                    presses += if text.contains(['\r', '\n']) {
                        text.matches(['\r', '\n']).count()
                    } else {
                        text.chars().count()
                    };
                    enter = true;
                    if opened {
                        unchecked = true;
                    }
                }
            } else if kind == "focus" && raw.get("uri").is_some_and(|v| !v.is_null()) {
                opened = true;
            }
        }
    }
    (!points.is_empty() || enter || unplaced).then_some(PurchaseProbe::Desktop {
        enter,
        points,
        unplaced,
        unchecked,
        presses,
        acts,
    })
}

impl PurchaseProbe {
    /// Presses this call makes (dialog accounting).
    pub fn presses(&self) -> usize {
        match self {
            PurchaseProbe::Browser { presses, .. } => *presses,
            PurchaseProbe::Desktop { presses, .. } => *presses,
        }
    }

    /// Steps that are not pointer moves (dialog
    /// accounting).
    pub fn acts(&self) -> usize {
        match self {
            PurchaseProbe::Browser { acts, .. } => *acts,
            PurchaseProbe::Desktop { acts, .. } => *acts,
        }
    }
}
