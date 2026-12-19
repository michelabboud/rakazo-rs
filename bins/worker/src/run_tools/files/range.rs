//! The line range a `read_file` returns (TOOL-16
//! T16-5): text with `offset`/`limit`, cut so the
//! serialized result stays within the tool-result
//! text limit, never inside a character. TS:
//! `readFileRangeResult` in `workspace-file-tools.ts`
//! and `TOOL_RESULT_TEXT_LIMIT` in pi runtime limits.

use serde_json::{Value, json};

/// Serialized-result ceiling in UTF-16 units (TS
/// `TOOL_RESULT_TEXT_LIMIT`).
pub const TOOL_RESULT_TEXT_LIMIT: usize = 12_000;

/// An optional argument the model must send as a
/// positive whole number; anything else is ignored.
pub fn positive_integer_arg(value: Option<&Value>) -> Option<usize> {
    match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|number| *number >= 1)
            .map(|number| number as usize),
        _ => None,
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The serialized length TS measures: `JSON.stringify`
/// output counted in UTF-16 units.
fn serialized_len(value: &Value) -> usize {
    utf16_len(&serde_json::to_string(value).unwrap_or_default())
}

/// The longest prefix of `text` whose JSON string
/// form fits in `budget` UTF-16 units.
fn json_escaped_prefix(text: &str, budget: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut used = 0usize;
    let mut index = 0usize;
    while index < units.len() {
        let code = units[index];
        let (cost, width) = if (0xd800..=0xdbff).contains(&code) {
            match units.get(index + 1) {
                Some(next) if (0xdc00..=0xdfff).contains(next) => (2, 2),
                _ => (6, 1),
            }
        } else if (0xdc00..=0xdfff).contains(&code) {
            (6, 1)
        } else if matches!(code, 0x22 | 0x5c | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d) {
            (2, 1)
        } else if code < 0x20 {
            (6, 1)
        } else {
            (1, 1)
        };
        if used + cost > budget {
            break;
        }
        used += cost;
        index += width;
    }
    String::from_utf16_lossy(&units[..index])
}

/// Pick the line range one `read_file` call returns.
/// A range reaching the last line keeps the file's
/// trailing newline, so chunks rejoin exactly.
pub fn read_file_range(
    file_path: &str,
    text: &str,
    offset_arg: Option<&Value>,
    limit_arg: Option<&Value>,
) -> Value {
    let ends_with_newline = text.ends_with('\n');
    let body = if ends_with_newline {
        &text[..text.len() - 1]
    } else {
        text
    };
    let offset = positive_integer_arg(offset_arg).unwrap_or(1);
    let limit = positive_integer_arg(limit_arg);
    let mut total_lines = 1usize;
    let mut start = 0usize;
    for (at, _) in body.match_indices('\n') {
        total_lines += 1;
        if total_lines == offset {
            start = at + 1;
        }
    }
    if offset > total_lines {
        return json!({
            "error": format!("offset {offset} is past the end of the file, which has {total_lines} lines"),
            "path": file_path,
            "totalLines": total_lines,
        });
    }
    let cap = limit.unwrap_or(total_lines).min(total_lines - offset + 1);
    let mut lines: Vec<&str> = Vec::new();
    let mut used = 0usize;
    let mut at = start;
    while lines.len() < cap && used <= TOOL_RESULT_TEXT_LIMIT {
        let line = match body[at..].find('\n') {
            Some(end) => {
                let line = &body[at..at + end];
                at += end + 1;
                line
            }
            None => {
                let line = &body[at..];
                at = body.len();
                line
            }
        };
        used += utf16_len(line) + 1;
        lines.push(line);
        if at > body.len() {
            break;
        }
    }
    let wanted = lines.len();
    let range_result = |count: usize| -> Value {
        let end_line = offset + count - 1;
        let mut range = lines[..count].join("\n");
        if end_line == total_lines && ends_with_newline {
            range.push('\n');
        }
        let mut result = json!({
            "path": file_path,
            "content": range,
            "totalLines": total_lines,
            "startLine": offset,
            "endLine": end_line,
        });
        if end_line < total_lines {
            result["nextOffset"] = json!(end_line + 1);
            result["note"] = json!(format!(
                "the file continues; call read_file again with offset: {}",
                end_line + 1
            ));
        }
        result
    };
    if serialized_len(&range_result(wanted)) <= TOOL_RESULT_TEXT_LIMIT {
        return range_result(wanted);
    }
    let mut lo = 0usize;
    let mut hi = wanted - 1;
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if serialized_len(&range_result(mid)) <= TOOL_RESULT_TEXT_LIMIT {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo > 0 {
        return range_result(lo);
    }
    let mut cut_base = json!({
        "path": file_path,
        "totalLines": total_lines,
        "startLine": offset,
        "endLine": offset,
    });
    if offset < total_lines {
        cut_base["nextOffset"] = json!(offset + 1);
    }
    cut_base["note"] = json!(format!(
        "line {offset} is longer than the result limit and is cut{}",
        if offset < total_lines {
            format!("; continue with offset: {}", offset + 1)
        } else {
            String::new()
        }
    ));
    let mut empty = cut_base.clone();
    empty["content"] = json!("");
    let budget = TOOL_RESULT_TEXT_LIMIT.saturating_sub(serialized_len(&empty));
    cut_base["content"] = json!(json_escaped_prefix(
        lines.first().copied().unwrap_or(""),
        budget
    ));
    cut_base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_rejoin_exactly() {
        let text = (1..=50)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let first = read_file_range("f.txt", &text, None, Some(&json!(20)));
        assert_eq!(first["nextOffset"], json!(21));
        assert_eq!(first["startLine"], json!(1));
        assert_eq!(first["endLine"], json!(20));
        let second = read_file_range("f.txt", &text, Some(&json!(21)), Some(&json!(20)));
        assert_eq!(second["endLine"], json!(40));
        let third = read_file_range("f.txt", &text, Some(&json!(41)), Some(&json!(20)));
        assert_eq!(third["endLine"], json!(50));
        assert!(third.get("nextOffset").is_none());
        // Chunks rejoin with the newline between them
        // (TS `chunks.map(content).join("\n")`); the
        // last chunk keeps the file's trailing newline.
        let joined = format!(
            "{}\n{}\n{}",
            first["content"].as_str().unwrap(),
            second["content"].as_str().unwrap(),
            third["content"].as_str().unwrap()
        );
        assert_eq!(joined, text);
    }

    #[test]
    fn whole_file_and_offset_past_end() {
        let whole = read_file_range("f.txt", "a\nb\n", None, None);
        assert_eq!(whole["content"], json!("a\nb\n"));
        assert_eq!(whole["totalLines"], json!(2));
        let past = read_file_range("f.txt", "a\nb\n", Some(&json!(9)), None);
        assert_eq!(
            past["error"],
            json!("offset 9 is past the end of the file, which has 2 lines")
        );
        let ignored = read_file_range("f.txt", "a\nb\n", Some(&json!(1.5)), Some(&json!(0)));
        assert_eq!(ignored["content"], json!("a\nb\n"));
    }

    #[test]
    fn long_line_is_cut_on_a_character_boundary() {
        let text = format!("{}é{}\n", "x".repeat(200), "y".repeat(20_000));
        let result = read_file_range("f.txt", &text, None, None);
        assert!(serialized_len(&result) <= TOOL_RESULT_TEXT_LIMIT);
        assert!(result["note"].as_str().unwrap().contains("is cut"));
        let content = result["content"].as_str().unwrap();
        assert!(content.starts_with("xxx"));
        assert!(content.is_char_boundary(content.len()));
    }
}
