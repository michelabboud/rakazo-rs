//! Stable JSON and approval effect keys: TS
//! `stableJsonValue` / `approvalEffectKey` in
//! `packages/core/src/node/approval-effect-key.ts`.
//! Object keys sort by UTF-16 code units at every
//! depth (JavaScript's default sort) and numbers
//! print as JavaScript prints them.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Stable JSON with UTF-16 key order and JS number printing.
/// `None` for a non-finite number (never a valid JSON value
/// after parsing, but checked all the same).
pub fn stable_json_utf16(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".to_owned()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::String(text) => serde_json::to_string(text).ok(),
        Value::Number(number) => {
            let parsed = number.as_f64()?;
            js_number(parsed)
        }
        Value::Array(items) => {
            let mut parts = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    parts.push(',');
                }
                parts.push_str(&stable_json_utf16(item)?);
            }
            parts.push(']');
            Some(parts)
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_by(|left, right| {
                left.encode_utf16().cmp(right.encode_utf16())
            });
            let mut parts = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    parts.push(',');
                }
                parts.push_str(&serde_json::to_string(*key).ok()?);
                parts.push(':');
                parts.push_str(&stable_json_utf16(&object[*key])?);
            }
            parts.push('}');
            Some(parts)
        }
    }
}

/// JavaScript `Number.prototype.toString()` for a finite
/// f64: shortest digits, plain notation between 1e-6 and
/// 1e21, exponential outside with a signed exponent.
pub fn js_number(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        return Some("0".to_owned());
    }
    let sign = if value < 0.0 { "-" } else { "" };
    // Rust's LowerExp gives shortest digits in scientific form.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e')?;
    let exponent: i32 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_start_matches('0');
    let digits = digits.trim_end_matches('0');
    if digits.is_empty() {
        return Some("0".to_owned());
    }
    // value = digits * 10^(exponent - (len-1)); JS reads n as
    // the point position: value = 0.digits * 10^n.
    let n = exponent + 1;
    let k = digits.len() as i32;
    let text = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let exp = n - 1;
        let sign_char = if exp >= 0 { "+" } else { "-" };
        if k == 1 {
            format!("{digits}e{sign_char}{}", exp.abs())
        } else {
            format!("{}.{}e{sign_char}{}", &digits[..1], &digits[1..], exp.abs())
        }
    };
    Some(format!("{sign}{text}"))
}

/// The digest and unsuffixed key for one call.
pub fn effect_key(run_id: &str, tool_name: &str, args: &Value) -> Option<(String, String)> {
    let stable = stable_json_utf16(args)?;
    let digest = Sha256::digest(stable.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let base = format!("{run_id}:{tool_name}:{hex}");
    Some((hex, base))
}

/// TS `approvalEffectKey`: `runId:toolName:sha256(stable args)`.
pub fn approval_effect_key(run_id: &str, tool_name: &str, args: &Value) -> Option<String> {
    effect_key(run_id, tool_name, args).map(|(_, base)| base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base_key_form() {
        let base = approval_effect_key("run1", "tool", &json!({"b": 1, "a": 2})).unwrap();
        let again = approval_effect_key("run1", "tool", &json!({"a": 2, "b": 1})).unwrap();
        assert_eq!(base, again);
        assert!(base.starts_with("run1:tool:"));
        assert_eq!(base.len(), "run1:tool:".len() + 64);
    }
}
