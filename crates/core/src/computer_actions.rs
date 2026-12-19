//! Parsing and judging desktop actions (TOOL-18
//! step 1): TS `parseComputerActions` and the
//! unchanged-picture guard in `computer-tools.ts`,
//! with `MAX_ACTIONS_PER_CALL` from `tool-loop.ts`.
//! Pure: every refusal carries TS's exact text.

use serde_json::{Value, json};

/// Most actions one call may carry, expanded (TS
/// `MAX_ACTIONS_PER_CALL`).
pub const MAX_ACTIONS_PER_CALL: usize = 24;

/// Identical visual actions that leave the frame
/// unchanged before the guard stops repeating them.
pub const MAX_CONSECUTIVE_UNCHANGED_VISUAL_ACTIONS: usize = 3;

const PREVIOUS_SCREENSHOT_VALID: &str =
    "The previous screenshot remains valid; this identical frame was omitted.";

/// One normalized desktop action (TS `ComputerAction`).
#[derive(Clone, Debug, PartialEq)]
pub enum ComputerAction {
    /// Mouse action at a point (`click`/`move`/`down`/`up`).
    Pointer {
        x: f64,
        y: f64,
        pointer_type: String,
        button: String,
    },
    /// Text typed through the clipboard (`type`).
    Clipboard { text: String },
    /// A key press with modifiers.
    Key {
        key: String,
        modifiers: Option<Vec<String>>,
    },
    /// Wheel at a point or the pointer.
    Scroll {
        direction: String,
        amount: f64,
        x: Option<f64>,
        y: Option<f64>,
    },
    /// Pause before the next action.
    Wait { ms: u64 },
    /// Raise (or launch) an application, optionally at a URI.
    Focus {
        application: String,
        uri: Option<String>,
    },
    /// Open a path or URL in its default app.
    Open { path: String },
}

impl ComputerAction {
    /// The TS kind name.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pointer { .. } => "pointer",
            Self::Clipboard { .. } => "clipboard",
            Self::Key { .. } => "key",
            Self::Scroll { .. } => "scroll",
            Self::Wait { .. } => "wait",
            Self::Focus { .. } => "focus",
            Self::Open { .. } => "open",
        }
    }

    /// Whether this action can change what the frame shows.
    pub fn is_visual(&self) -> bool {
        matches!(
            self,
            Self::Scroll { .. } | Self::Pointer { .. } | Self::Key { .. }
        )
    }

    /// The JSON form TS stringifies for the visual-loop key:
    /// field order and omitted optionals match the TS objects.
    pub fn to_json(&self) -> Value {
        fn num(value: f64) -> Value {
            if value.is_finite() && value.fract() == 0.0 {
                json!(value as i64)
            } else {
                json!(value)
            }
        }
        match self {
            Self::Pointer {
                x,
                y,
                pointer_type,
                button,
            } => {
                json!({"kind": "pointer", "x": num(*x), "y": num(*y), "type": pointer_type, "button": button})
            }
            Self::Clipboard { text } => json!({"kind": "clipboard", "text": text}),
            Self::Key { key, modifiers } => {
                let mut value = json!({"kind": "key", "key": key});
                if let Some(modifiers) = modifiers {
                    value["modifiers"] = json!(modifiers);
                }
                value
            }
            Self::Scroll {
                direction,
                amount,
                x,
                y,
            } => {
                let mut value =
                    json!({"kind": "scroll", "direction": direction, "amount": num(*amount)});
                if let (Some(x), Some(y)) = (x, y) {
                    value["x"] = num(*x);
                    value["y"] = num(*y);
                }
                value
            }
            Self::Wait { ms } => json!({"kind": "wait", "ms": ms}),
            Self::Focus { application, uri } => {
                let mut value = json!({"kind": "focus", "application": application});
                if let Some(uri) = uri {
                    value["uri"] = json!(uri);
                }
                value
            }
            Self::Open { path } => json!({"kind": "open", "path": path}),
        }
    }
}

/// JS `String(value)` for the shapes tool args carry.
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            // JS prints whole doubles without a fraction.
            if let Some(int) = number.as_i64() {
                if number.as_u64().is_some() && int >= 0 {
                    return number.as_u64().unwrap().to_string();
                }
                return int.to_string();
            }
            match number.as_f64() {
                Some(float) if float.fract() == 0.0 && float.is_finite() => {
                    format!("{}", float as i64)
                }
                Some(float) => format!("{float}"),
                None => number.to_string(),
            }
        }
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn finite_coordinate(value: Option<&Value>, name: &str) -> Result<f64, String> {
    // Number(null), Number(""), Number(true) and Number([])
    // are all valid JS, and would click at 0; only a number
    // or a non-blank numeric string counts as given.
    let number = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    let number = number.map(|number| number.round());
    match number {
        Some(number) if number.is_finite() && (0.0..=100_000.0).contains(&number) => Ok(number),
        _ => Err(format!(
            "computer action {name} must be a non-negative coordinate"
        )),
    }
}

fn bounded_number(value: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let number = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
        _ => None,
    };
    match number {
        Some(number) if number.is_finite() => number.round().clamp(min, max),
        _ => fallback,
    }
}

fn scroll_direction(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some(direction @ ("up" | "down" | "left" | "right")) => direction.to_owned(),
        _ => "down".to_owned(),
    }
}

/// Whether the raw action doubles (TS `computerActionCount`).
fn counts_double(action: &Value) -> usize {
    if action.get("kind").and_then(Value::as_str) == Some("click")
        && action.get("double") == Some(&Value::Bool(true))
    {
        2
    } else {
        1
    }
}

/// Parse the model's `actions` argument (TS
/// `parseComputerActions`): at most 24 before and
/// after expansion, every refusal worded as TS words it.
pub fn parse_computer_actions(value: &Value) -> Result<Vec<ComputerAction>, String> {
    let Some(raw_actions) = value.as_array() else {
        return Err("computer_act requires at least one action".to_owned());
    };
    if raw_actions.is_empty() {
        return Err("computer_act requires at least one action".to_owned());
    }
    if raw_actions.len() > MAX_ACTIONS_PER_CALL {
        return Err(format!(
            "computer_act accepts at most {MAX_ACTIONS_PER_CALL} actions but got {}; none ran. Send the first {MAX_ACTIONS_PER_CALL} or fewer now, then the rest in a separate call.",
            raw_actions.len()
        ));
    }
    let mut actions: Vec<ComputerAction> = Vec::new();
    for raw in raw_actions {
        let Some(action) = raw.as_object() else {
            return Err("computer action must be an object".to_owned());
        };
        let kind = match action.get("kind") {
            None | Some(Value::Null) => String::new(),
            Some(other) => js_string(other),
        };
        match kind.as_str() {
            "click" | "move" | "down" | "up" => {
                let x = finite_coordinate(action.get("x"), "x")?;
                let y = finite_coordinate(action.get("y"), "y")?;
                let pointer = ComputerAction::Pointer {
                    x,
                    y,
                    pointer_type: kind.clone(),
                    button: if action.get("button").and_then(Value::as_str) == Some("right") {
                        "right".to_owned()
                    } else {
                        "left".to_owned()
                    },
                };
                if counts_double(raw) == 2 {
                    actions.push(pointer.clone());
                }
                actions.push(pointer);
            }
            "type" => {
                let text = match action.get("text") {
                    None | Some(Value::Null) => String::new(),
                    Some(other) => js_string(other),
                };
                actions.push(ComputerAction::Clipboard { text });
            }
            "key" => {
                let modifiers = match action.get("modifiers") {
                    Some(Value::Array(items)) => Some(items.iter().map(js_string).collect()),
                    _ => None,
                };
                actions.push(ComputerAction::Key {
                    key: match action.get("key") {
                        None | Some(Value::Null) => String::new(),
                        Some(other) => js_string(other),
                    },
                    modifiers,
                });
            }
            "scroll" => {
                let at = if !action.contains_key("x") && !action.contains_key("y") {
                    (None, None)
                } else {
                    (
                        Some(finite_coordinate(action.get("x"), "x")?),
                        Some(finite_coordinate(action.get("y"), "y")?),
                    )
                };
                let amount = match action.get("amount") {
                    Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
                    Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                actions.push(ComputerAction::Scroll {
                    direction: scroll_direction(action.get("direction")),
                    amount: if amount > 0.0 {
                        bounded_number(action.get("amount"), 1.0, 20.0, 3.0)
                    } else {
                        3.0
                    },
                    x: at.0,
                    y: at.1,
                });
            }
            "wait" => {
                actions.push(ComputerAction::Wait {
                    ms: bounded_number(action.get("ms"), 0.0, 5_000.0, 350.0) as u64,
                });
            }
            "focus" => {
                let application = match action.get("application") {
                    None | Some(Value::Null) => String::new(),
                    Some(other) => js_string(other),
                }
                .trim()
                .to_owned();
                if application.is_empty() {
                    return Err("computer action focus requires an application".to_owned());
                }
                let uri = action
                    .get("uri")
                    .filter(|uri| !matches!(uri, Value::Null))
                    .map(js_string);
                actions.push(ComputerAction::Focus { application, uri });
            }
            other => {
                return Err(format!(
                    "unsupported computer action {}",
                    if other.is_empty() { "(missing)" } else { other }
                ));
            }
        }
    }
    if actions.len() > MAX_ACTIONS_PER_CALL {
        return Err(format!(
            "computer_act accepts at most {MAX_ACTIONS_PER_CALL} actions but got {} after expansion; none ran. Send fewer now, then the rest in a separate call. A double click counts as two actions.",
            actions.len()
        ));
    }
    Ok(actions)
}

/// Stable identity for scroll, pointer and key actions.
pub fn computer_visual_action_key(actions: &[ComputerAction]) -> Option<String> {
    let visual: Vec<&ComputerAction> = actions.iter().filter(|a| a.is_visual()).collect();
    if visual.is_empty() {
        return None;
    }
    let mut text = String::from("[");
    for (index, action) in visual.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        text.push_str(&serde_json::to_string(&action.to_json()).unwrap_or_default());
    }
    text.push(']');
    Some(text)
}

/// Typing and other non-wait actions still need to run.
fn batch_escapes_visual_guard(actions: &[ComputerAction]) -> bool {
    actions
        .iter()
        .any(|action| !matches!(action, ComputerAction::Wait { .. }) && !action.is_visual())
}

/// Consecutive identical visual actions on one frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnchangedVisualStreak {
    pub frame_id: Option<String>,
    pub action_key: Option<String>,
    pub count: usize,
}

/// Count identical visual actions keeping the same frame.
pub fn advance_unchanged_visual_guard(
    streak: &UnchangedVisualStreak,
    frame_id: &str,
    action_key: Option<&str>,
) -> (UnchangedVisualStreak, bool) {
    if streak.frame_id.as_deref() != Some(frame_id) {
        return (
            UnchangedVisualStreak {
                frame_id: Some(frame_id.to_owned()),
                action_key: None,
                count: 0,
            },
            false,
        );
    }
    let Some(action_key) = action_key else {
        return (streak.clone(), false);
    };
    let count = if streak.action_key.as_deref() == Some(action_key) {
        streak.count + 1
    } else {
        1
    };
    (
        UnchangedVisualStreak {
            frame_id: Some(frame_id.to_owned()),
            action_key: Some(action_key.to_owned()),
            count,
        },
        count >= MAX_CONSECUTIVE_UNCHANGED_VISUAL_ACTIONS,
    )
}

/// Refuse a matching visual batch. Waits do not exempt it;
/// typing does.
pub fn unchanged_visual_action_blocked(
    streak: &UnchangedVisualStreak,
    actions: &[ComputerAction],
) -> bool {
    if batch_escapes_visual_guard(actions) {
        return false;
    }
    match computer_visual_action_key(actions) {
        Some(key) => {
            key == streak.action_key.clone().unwrap_or_default()
                && streak.count >= MAX_CONSECUTIVE_UNCHANGED_VISUAL_ACTIONS
        }
        None => false,
    }
}

fn unchanged_screen_details(frame_id: &Option<String>, unchanged_visual_count: usize) -> Value {
    let mut details = json!({
        "frameId": frame_id,
        "screenUnchanged": true,
        "screenshotOmitted": true,
        "previousScreenshotValid": true,
    });
    if unchanged_visual_count > 0 {
        details["unchangedVisualCount"] = json!(unchanged_visual_count);
    }
    if unchanged_visual_count >= MAX_CONSECUTIVE_UNCHANGED_VISUAL_ACTIONS {
        details["unchangedVisualLoop"] = json!(true);
    }
    details
}

/// Inputs for [`observation_tool_text`].
pub struct ObservationText<'a> {
    pub note: &'a str,
    pub frame_id: &'a str,
    pub captured_at: &'a str,
    pub width: u32,
    pub height: u32,
    pub cursor: Option<&'a Value>,
    pub active_window: Option<&'a Value>,
    pub previous_frame_id: Option<&'a str>,
    pub unchanged_visual_count: usize,
}

/// The text and stored details an observation formats to
/// (TS `observationToolResult` minus the image content,
/// which the worker adds when the frame changed).
pub fn observation_tool_text(input: &ObservationText<'_>) -> (String, Value, bool) {
    let ObservationText {
        note,
        frame_id,
        captured_at,
        width,
        height,
        cursor,
        active_window,
        previous_frame_id,
        unchanged_visual_count,
    } = input;
    let (note, frame_id, captured_at) = (*note, *frame_id, *captured_at);
    let (width, height, unchanged_visual_count) = (*width, *height, *unchanged_visual_count);
    let (cursor, active_window, previous_frame_id) = (*cursor, *active_window, *previous_frame_id);
    let unchanged = previous_frame_id == Some(frame_id);
    let visual_loop =
        unchanged && unchanged_visual_count >= MAX_CONSECUTIVE_UNCHANGED_VISUAL_ACTIONS;
    let mut details = json!({
        "frameId": frame_id,
        "capturedAt": captured_at,
        "width": width,
        "height": height,
        "cursor": cursor,
        "activeWindow": active_window,
    });
    if unchanged {
        let extra = unchanged_screen_details(&Some(frame_id.to_owned()), unchanged_visual_count);
        if let (Value::Object(mut base), Value::Object(extra)) = (details.clone(), extra) {
            for (key, value) in extra {
                base.insert(key, value);
            }
            details = Value::Object(base);
        }
    }
    let status = if unchanged {
        if visual_loop {
            format!(
                " (screen unchanged). {PREVIOUS_SCREENSHOT_VALID} {}",
                visual_loop_guidance(unchanged_visual_count)
            )
        } else {
            format!(" (screen unchanged). {PREVIOUS_SCREENSHOT_VALID}")
        }
    } else {
        String::new()
    };
    (format!("{note}{status}\n{details}"), details, unchanged)
}

fn visual_loop_guidance(count: usize) -> String {
    format!(
        "The same visual action has left the screen unchanged {count} times. Stop repeating it and use browser_snapshot or a different action."
    )
}

/// The refused-repeat result's text and details (TS
/// `unchangedVisualLoopToolResult`).
pub fn unchanged_visual_loop_text(streak: &UnchangedVisualStreak) -> (String, Value) {
    let details = unchanged_screen_details(&streak.frame_id, streak.count);
    let text = format!(
        "The same visual action left the screen unchanged {} times and was not run again. The previous screenshot remains valid. Use browser_snapshot or a different action.\n{}",
        streak.count, details
    );
    (text, details)
}

const MUTATING_PAGE_BROWSER_TOOLS: [&str; 2] = ["browser_navigate", "browser_act"];

fn page_browser_mutation_succeeded(result: &Value) -> bool {
    let Some(record) = result.as_object() else {
        return false;
    };
    if record.get("fallback").and_then(Value::as_str) == Some("computer_act") {
        return false;
    }
    if record
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| !error.is_empty())
    {
        return false;
    }
    record.get("ok") != Some(&Value::Bool(false))
}

/// A successful page mutation can change the live view
/// without a new desktop frame (TS
/// `unchangedVisualStreakAfterPageBrowser`).
pub fn unchanged_visual_streak_after_page_browser(
    streak: &UnchangedVisualStreak,
    tool_name: &str,
    result: &Value,
) -> UnchangedVisualStreak {
    if !MUTATING_PAGE_BROWSER_TOOLS.contains(&tool_name) || !page_browser_mutation_succeeded(result)
    {
        return streak.clone();
    }
    UnchangedVisualStreak::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value) -> Result<Vec<ComputerAction>, String> {
        parse_computer_actions(&value)
    }

    #[test]
    fn over_limit_tells_how_to_recover() {
        let batch: Vec<Value> = (0..30)
            .map(|_| json!({"kind": "click", "x": 1, "y": 1}))
            .collect();
        assert_eq!(
            parse(json!(batch)).unwrap_err(),
            "computer_act accepts at most 24 actions but got 30; none ran. Send the first 24 or fewer now, then the rest in a separate call."
        );
        let batch: Vec<Value> = (0..24)
            .map(|_| json!({"kind": "click", "x": 1, "y": 1}))
            .collect();
        assert!(parse(json!(batch)).is_ok());
        assert_eq!(
            parse(json!([])).unwrap_err(),
            "computer_act requires at least one action"
        );
        assert_eq!(
            parse(json!({"kind": "click"})).unwrap_err(),
            "computer_act requires at least one action"
        );
    }

    #[test]
    fn normalizes_a_bounded_batch() {
        let actions = parse(json!([
            {"kind": "click", "x": 20.4, "y": 30.6},
            {"kind": "type", "text": "hello"},
            {"kind": "scroll", "direction": "up", "amount": 999},
            {"kind": "focus", "application": "xterm"},
        ]))
        .unwrap();
        assert_eq!(
            actions,
            vec![
                ComputerAction::Pointer {
                    x: 20.0,
                    y: 31.0,
                    pointer_type: "click".into(),
                    button: "left".into(),
                },
                ComputerAction::Clipboard {
                    text: "hello".into()
                },
                ComputerAction::Scroll {
                    direction: "up".into(),
                    amount: 20.0,
                    x: None,
                    y: None,
                },
                ComputerAction::Focus {
                    application: "xterm".into(),
                    uri: None,
                },
            ]
        );
    }

    #[test]
    fn scroll_points_directions_and_amounts() {
        let actions = parse(json!([
            {"kind": "scroll", "direction": "down", "amount": 4, "x": 600.4, "y": 419.6},
            {"kind": "scroll", "direction": "up"},
            {"kind": "scroll", "direction": "left", "amount": 0},
            {"kind": "scroll", "direction": "right", "amount": 25},
            {"kind": "scroll", "direction": "sideways", "amount": 2.6},
        ]))
        .unwrap();
        assert_eq!(
            actions[0],
            ComputerAction::Scroll {
                direction: "down".into(),
                amount: 4.0,
                x: Some(600.0),
                y: Some(420.0),
            }
        );
        assert_eq!(actions[1].to_json()["amount"], json!(3));
        assert_eq!(actions[2].to_json()["direction"], json!("left"));
        assert_eq!(actions[2].to_json()["amount"], json!(3));
        assert_eq!(actions[3].to_json()["amount"], json!(20));
        assert_eq!(actions[4].to_json()["direction"], json!("down"));
        assert_eq!(actions[4].to_json()["amount"], json!(3));
        assert_eq!(
            parse(json!([{"kind": "scroll", "direction": "down", "x": 600}])).unwrap_err(),
            "computer action y must be a non-negative coordinate"
        );
        assert_eq!(
            parse(json!([{"kind": "scroll", "direction": "down", "x": -1, "y": 420}])).unwrap_err(),
            "computer action x must be a non-negative coordinate"
        );
    }

    #[test]
    fn bad_coordinates_are_refused_not_zero() {
        for bad in [
            json!(null),
            json!(""),
            json!("  "),
            json!(true),
            json!([]),
            json!({}),
        ] {
            assert_eq!(
                parse(json!([{"kind": "click", "x": bad, "y": 10}])).unwrap_err(),
                "computer action x must be a non-negative coordinate"
            );
            assert_eq!(
                parse(json!([{"kind": "scroll", "direction": "down", "x": bad, "y": 5}]))
                    .unwrap_err(),
                "computer action x must be a non-negative coordinate"
            );
        }
        assert_eq!(
            parse(json!([{"kind": "click", "x": 0, "y": "12.4"}])).unwrap(),
            vec![ComputerAction::Pointer {
                x: 0.0,
                y: 12.0,
                pointer_type: "click".into(),
                button: "left".into(),
            }]
        );
    }

    #[test]
    fn focus_uri_and_missing_application() {
        let actions = parse(json!([
            {"kind": "focus", "application": "chromium", "uri": "https://example.test"},
        ]))
        .unwrap();
        assert_eq!(actions[0].to_json()["uri"], json!("https://example.test"));
        assert_eq!(
            parse(json!([{"kind": "focus"}])).unwrap_err(),
            "computer action focus requires an application"
        );
        assert_eq!(
            parse(json!([{"kind": "focus", "application": "   "}])).unwrap_err(),
            "computer action focus requires an application"
        );
        assert_eq!(
            parse(json!([{"kind": "dance"}])).unwrap_err(),
            "unsupported computer action dance"
        );
        assert_eq!(
            parse(json!([{}])).unwrap_err(),
            "unsupported computer action (missing)"
        );
        assert_eq!(
            parse(json!([5])).unwrap_err(),
            "computer action must be an object"
        );
    }

    #[test]
    fn double_click_expansion_counts() {
        let batch: Vec<Value> = (0..13)
            .map(|_| json!({"kind": "click", "x": 10, "y": 10, "double": true}))
            .collect();
        assert_eq!(
            parse(json!(batch)).unwrap_err(),
            "computer_act accepts at most 24 actions but got 26 after expansion; none ran. Send fewer now, then the rest in a separate call. A double click counts as two actions."
        );
        let batch: Vec<Value> = (0..12)
            .map(|_| json!({"kind": "click", "x": 10, "y": 10, "double": true}))
            .collect();
        assert_eq!(parse(json!(batch)).unwrap().len(), 24);
    }

    #[test]
    fn visual_keys_tell_scrolls_apart() {
        let here = computer_visual_action_key(
            &parse(json!([{"kind": "scroll", "direction": "down", "x": 100, "y": 200}])).unwrap(),
        );
        let there = computer_visual_action_key(
            &parse(json!([{"kind": "scroll", "direction": "down", "x": 900, "y": 200}])).unwrap(),
        );
        assert_ne!(here, there);
        assert_eq!(
            computer_visual_action_key(&parse(json!([{"kind": "type", "text": "x"}])).unwrap()),
            None
        );
    }

    #[test]
    fn unchanged_streak_blocks_the_fourth_repeat() {
        let actions = parse(json!([{"kind": "scroll", "direction": "down", "amount": 3}])).unwrap();
        let key = computer_visual_action_key(&actions).unwrap();
        let mut streak = UnchangedVisualStreak::default();
        for expected in [0usize, 1, 2, 3] {
            let (next, engaged) = advance_unchanged_visual_guard(&streak, "f1", Some(&key));
            streak = next;
            assert_eq!(streak.count, expected);
            assert_eq!(engaged, expected >= 3);
        }
        assert!(unchanged_visual_action_blocked(&streak, &actions));
        // Waits do not exempt the batch; typing does.
        let padded = parse(json!([
            {"kind": "scroll", "direction": "down", "amount": 3},
            {"kind": "wait", "ms": 100},
        ]))
        .unwrap();
        assert!(unchanged_visual_action_blocked(&streak, &padded));
        let typing = parse(json!([
            {"kind": "scroll", "direction": "down", "amount": 3},
            {"kind": "type", "text": "x"},
        ]))
        .unwrap();
        assert!(!unchanged_visual_action_blocked(&streak, &typing));
        // A new frame clears the streak.
        let (next, engaged) = advance_unchanged_visual_guard(&streak, "f2", Some(&key));
        assert_eq!(next.count, 0);
        assert!(!engaged);
        // A successful page mutation clears it too.
        let cleared = unchanged_visual_streak_after_page_browser(
            &streak,
            "browser_act",
            &json!({"ok": true}),
        );
        assert_eq!(cleared.count, 0);
        let kept = unchanged_visual_streak_after_page_browser(
            &streak,
            "browser_act",
            &json!({"fallback": "computer_act"}),
        );
        assert_eq!(kept.count, 3);
    }

    #[test]
    fn observation_text_omits_unchanged_frames() {
        let (text, details, unchanged) = observation_tool_text(&ObservationText {
            note: "computer observed",
            frame_id: "f1",
            captured_at: "2026-01-01T00:00:00Z",
            width: 800,
            height: 600,
            cursor: None,
            active_window: None,
            previous_frame_id: Some("f1"),
            unchanged_visual_count: 0,
        });
        assert!(unchanged);
        assert!(text.contains("(screen unchanged)"));
        assert_eq!(details["screenUnchanged"], json!(true));
        assert_eq!(details["screenshotOmitted"], json!(true));
        let (text, _details, unchanged) = observation_tool_text(&ObservationText {
            note: "computer observed",
            frame_id: "f2",
            captured_at: "2026-01-01T00:00:00Z",
            width: 800,
            height: 600,
            cursor: None,
            active_window: None,
            previous_frame_id: Some("f1"),
            unchanged_visual_count: 0,
        });
        assert!(!unchanged);
        assert!(text.starts_with("computer observed\n"));
    }
}
