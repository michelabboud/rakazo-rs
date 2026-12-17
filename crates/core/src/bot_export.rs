//! Pure bot-export rules (ACC-18): the file name each bot's
//! export gets in a zip (E12), workspace file encoding (E5),
//! whether the import takes an export (E8), and the archive
//! accounting (E7). TS sources:
//! `packages/core/src/agent-import/rakazo-bot.ts`,
//! `packages/core/src/agent-import/rakazo-export.ts`,
//! `packages/contracts/src/integrations/agent-import.ts`,
//! `apps/api/src/bots/bot-export.ts`.

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

/// `RAKAZO_EXPORT_MAX_BYTES`: one bot's export file, as written.
pub const EXPORT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// `GROK_BOT_EXPORT_MAX_LENGTH`: the kept import JSON, in UTF-16 units.
pub const IMPORT_MAX_UTF16: usize = 1_000_000;
/// `AGENT_IMPORT_MAX_FILES`: memory and routines each, as imported.
pub const IMPORT_MAX_ITEMS: usize = 500;
/// `AGENT_IMPORT_ARCHIVE_LIMITS.archiveBytes`: the zip of exports.
pub const ARCHIVE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// `ZIP_ENTRY_OVERHEAD_BYTES`: a zip's own headers and directory,
/// per entry, besides its name.
pub const ENTRY_OVERHEAD_BYTES: u64 = 128;
/// `RAKAZO_BOTS_EXPORT_MAX`: the most bots one export asks for.
pub const BOTS_EXPORT_MAX: usize = 1000;
/// `BOT_ID_MAX_LENGTH`: one asked-for bot id.
pub const BOT_ID_MAX_LENGTH: usize = 64;
/// The POST body limit (`RAKAZO_BOTS_EXPORT_MAX * (64 + 3) + 64`).
pub const POST_BODY_LIMIT_BYTES: usize = BOTS_EXPORT_MAX * (BOT_ID_MAX_LENGTH + 3) + 64;
/// `EXPORT_MESSAGE_PAGE_SIZE`: history is read in pages of this.
pub const MESSAGE_PAGE_SIZE: usize = 500;

/// Stays clear of every system's file name limit, with room for
/// a number and the ending (`EXPORT_NAME_MAX_BYTES`).
const NAME_MAX_BYTES: usize = 100;
const SAVED_SUFFIX: &str = "-export.json";
/// Names Windows keeps for devices, whatever follows the first
/// dot: con, prn, aux, nul, com1-9, lpt1-9.
fn is_device_name(head: &str) -> bool {
    let bytes = head.as_bytes();
    matches!(head, "con" | "prn" | "aux" | "nul")
        || (bytes.len() == 4
            && (bytes.starts_with(b"com") || bytes.starts_with(b"lpt"))
            && (b'1'..=b'9').contains(&bytes[3]))
}

/// One bot's file name stem (E12): NFC, lower case, runs of
/// separators become `-`, leading `.`/`-` go, at most 100 bytes
/// never splitting a character, trailing `.`/`-` go, empty is
/// `bot`, and a device-name head gains `-bot`.
fn export_stem(name: &str) -> String {
    let lowered: String = name.nfc().collect::<String>().to_lowercase();
    let mut cleaned = String::with_capacity(lowered.len());
    let mut separated = false;
    for ch in lowered.chars() {
        let separator = matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || ch.is_control()
            || ch.is_whitespace();
        if separator {
            if !separated {
                cleaned.push('-');
                separated = true;
            }
        } else {
            cleaned.push(ch);
            separated = false;
        }
    }
    let cleaned = cleaned.trim_start_matches(['.', '-']);
    let mut end = 0usize;
    let mut bytes = 0usize;
    for ch in cleaned.chars() {
        bytes += ch.len_utf8();
        if bytes > NAME_MAX_BYTES {
            break;
        }
        end += ch.len_utf8();
    }
    let trimmed = cleaned[..end].trim_end_matches(['.', '-']);
    let core = if trimmed.is_empty() { "bot" } else { trimmed };
    match core.split_once('.') {
        Some((head, rest)) => {
            let head = if is_device_name(head) {
                format!("{head}-bot")
            } else {
                head.to_string()
            };
            format!("{head}.{rest}")
        }
        None => {
            if is_device_name(core) {
                format!("{core}-bot")
            } else {
                core.to_string()
            }
        }
    }
}

/// The file name each bot's export gets in a zip of them, in
/// order (E12): none repeated, however written or cased.
pub fn bot_export_paths(names: &[String]) -> Vec<String> {
    let mut taken: Vec<String> = Vec::with_capacity(names.len());
    names
        .iter()
        .map(|name| {
            let stem = export_stem(name);
            let mut path = format!("{stem}{SAVED_SUFFIX}");
            let mut copy = 2u32;
            while taken.contains(&path) {
                path = format!("{stem}-{copy}{SAVED_SUFFIX}");
                copy += 1;
            }
            taken.push(path.clone());
            path
        })
        .collect()
}

fn base64_standard(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// One workspace file as the manifest carries it (E5): valid
/// UTF-8 stays readable text (a byte order mark is kept);
/// anything else is base64 so the bytes survive the JSON.
pub fn export_file(path: &str, content: &[u8]) -> Value {
    match std::str::from_utf8(content) {
        Ok(text) => serde_json::json!({ "path": path, "content": text }),
        Err(_) => serde_json::json!({
            "path": path,
            "content": base64_standard(content),
            "encoding": "base64",
        }),
    }
}

/// The length JavaScript counts: UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The call a message's client nonce names (`callIdFromClientNonce`):
/// `call:<callId>:<id>`; anything else is not a call message.
pub fn call_id_from_client_nonce(client_nonce: Option<&str>) -> Option<String> {
    let rest = client_nonce?.strip_prefix("call:")?;
    let at = rest.rfind(':')?;
    let call_id = &rest[..at];
    if call_id.is_empty() {
        None
    } else {
        Some(call_id.to_string())
    }
}

/// What one entry costs the archive besides its JSON (E7):
/// the entry overhead and twice the name's byte length.
pub fn entry_overhead(path: &str) -> u64 {
    ENTRY_OVERHEAD_BYTES + 2 * path.len() as u64
}

fn kept_bot(bot: &Map<String, Value>) -> Option<Map<String, Value>> {
    let text = |key: &str| bot.get(key).and_then(Value::as_str).map(str::to_string);
    let mut kept = Map::new();
    kept.insert("name".into(), Value::String(text("name")?));
    kept.insert("description".into(), Value::String(text("description")?));
    kept.insert("instructions".into(), Value::String(text("instructions")?));
    // Optional with a catch: a wrong-typed color is dropped.
    if let Some(color) = bot.get("color").and_then(Value::as_str) {
        kept.insert("color".into(), Value::String(color.to_string()));
    }
    if let Some(set) = bot.get("avatarSet").and_then(Value::as_str)
        && matches!(set, "organic" | "rakazo")
    {
        kept.insert("avatarSet".into(), Value::String(set.to_string()));
    }
    Some(kept)
}

/// What an import keeps of a manifest (`readRakazoBotExport` over
/// `RakazoBotImportSchema`), or `None` when it refuses the export
/// as not one. Key order is the schema's: version, memory,
/// routines, bot, leftOut.
fn kept_import(manifest: &Value) -> Option<Value> {
    let document = manifest.as_object()?;
    let bot = document.get("bot")?.as_object()?;
    let memory = document.get("memory")?.as_array()?;
    let routines = document.get("routines")?.as_array()?;
    let version_ok = matches!(document.get("version"), Some(v) if v.as_f64() == Some(1.0));
    if !version_ok {
        return None;
    }
    if memory.len().max(routines.len()) > IMPORT_MAX_ITEMS {
        return None;
    }
    let mut kept_memory = Vec::with_capacity(memory.len());
    for item in memory {
        let item = item.as_object()?;
        kept_memory.push(serde_json::json!({
            "path": Value::String(item.get("path")?.as_str()?.to_string()),
            "content": Value::String(item.get("content")?.as_str()?.to_string()),
        }));
    }
    let mut kept_routines = Vec::with_capacity(routines.len());
    for item in routines {
        let item = item.as_object()?;
        let crons = item.get("crons")?.as_array()?;
        if crons.iter().any(|c| !c.is_string()) {
            return None;
        }
        kept_routines.push(serde_json::json!({
            "name": Value::String(item.get("name")?.as_str()?.to_string()),
            "prompt": Value::String(item.get("prompt")?.as_str()?.to_string()),
            "crons": Value::Array(crons.clone()),
            "timezone": Value::String(item.get("timezone")?.as_str()?.to_string()),
        }));
    }
    let bot = kept_bot(bot)?;
    let mut left_out: Vec<Value> = Vec::new();
    for key in ["files", "history"] {
        if let Some(items) = document.get(key).and_then(Value::as_array)
            && !items.is_empty()
        {
            left_out.push(Value::String(key.to_string()));
        }
    }
    let mut kept = Map::new();
    kept.insert("version".into(), serde_json::json!(1));
    kept.insert("memory".into(), Value::Array(kept_memory));
    kept.insert("routines".into(), Value::Array(kept_routines));
    kept.insert("bot".into(), Value::Object(bot));
    kept.insert("leftOut".into(), Value::Array(left_out));
    Some(Value::Object(kept))
}

/// Whether Import takes this export (`importable`, E8): its
/// two-space JSON fits the byte cap, it reads as an export, and
/// the compact JSON of only what an import keeps is at most
/// 1,000,000 UTF-16 units.
pub fn importable_json(pretty_len: usize, manifest: &Value) -> bool {
    if pretty_len > EXPORT_MAX_BYTES {
        return false;
    }
    let Some(kept) = kept_import(manifest) else {
        return false;
    };
    let sent = serde_json::to_string(&kept).unwrap_or_default();
    utf16_len(&sent) <= IMPORT_MAX_UTF16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<String> {
        bot_export_paths(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn name_table() {
        assert_eq!(paths(&["CON"]), ["con-bot-export.json"]);
        assert_eq!(paths(&["con.txt"]), ["con-bot.txt-export.json"]);
        assert_eq!(paths(&["COM1"]), ["com1-bot-export.json"]);
        assert_eq!(paths(&["com0"]), ["com0-export.json"]);
        assert_eq!(paths(&[".hidden"]), ["hidden-export.json"]);
        assert_eq!(paths(&["a/b"]), ["a-b-export.json"]);
        assert_eq!(paths(&[""]), ["bot-export.json"]);
        assert_eq!(paths(&["..."]), ["bot-export.json"]);
        assert_eq!(
            paths(&["Max", "MAX", "max"]),
            ["max-export.json", "max-2-export.json", "max-3-export.json"]
        );
        assert_eq!(
            paths(&["a\\b:c*d?e\"f<g>h|i"]),
            ["a-b-c-d-e-f-g-h-i-export.json"]
        );
        assert_eq!(paths(&["  spaced  name "]), ["spaced-name-export.json"]);
    }

    #[test]
    fn name_truncates_at_100_bytes_without_splitting() {
        let long = "é".repeat(200);
        let got = paths(&[&long]);
        assert_eq!(got[0], format!("{}-export.json", "é".repeat(50)));
        // A trailing separator at the cut goes too.
        let cut = format!("{}-tail", "a".repeat(99));
        assert_eq!(paths(&[&cut])[0], format!("{}-export.json", "a".repeat(99)));
    }

    #[test]
    fn nfc_composes_before_cleaning() {
        // e + combining acute composes to one é.
        assert_eq!(paths(&["cafe\u{301}"]), ["café-export.json"]);
    }

    #[test]
    fn file_encoding() {
        assert_eq!(
            export_file("a.txt", b"hello"),
            serde_json::json!({ "path": "a.txt", "content": "hello" })
        );
        // A byte order mark stays text.
        assert_eq!(
            export_file("bom.txt", b"\xef\xbb\xbfhi"),
            serde_json::json!({ "path": "bom.txt", "content": "\u{feff}hi" })
        );
        assert_eq!(
            export_file("bin.dat", &[0xff, 0x00, 0x01]),
            serde_json::json!({ "path": "bin.dat", "content": "/wAB", "encoding": "base64" })
        );
        assert_eq!(
            export_file("one.bin", &[0xff]),
            serde_json::json!({ "path": "one.bin", "content": "/w==", "encoding": "base64" })
        );
    }

    #[test]
    fn utf16_and_call_nonce() {
        assert_eq!(utf16_len("é"), 1);
        assert_eq!(utf16_len("𝄞"), 2);
        assert_eq!(
            call_id_from_client_nonce(Some("call:abc:xyz")),
            Some("abc".into())
        );
        assert_eq!(call_id_from_client_nonce(Some("call:abc")), None);
        assert_eq!(call_id_from_client_nonce(Some("call::xyz")), None);
        assert_eq!(call_id_from_client_nonce(Some("other:a:b")), None);
        assert_eq!(call_id_from_client_nonce(None), None);
    }

    fn manifest() -> Value {
        serde_json::json!({
            "version": 1,
            "exportedAt": "2026-01-01T00:00:00.000Z",
            "bot": { "name": "B", "description": "", "instructions": "do", "color": "blue", "avatarSet": "organic" },
            "memory": [{ "path": "MEMORY.md", "content": "notes" }],
            "routines": [{ "name": "R", "prompt": "p", "crons": ["0 9 * * *"], "timezone": "UTC" }],
            "files": [],
            "history": [],
        })
    }

    #[test]
    fn importable_basics() {
        assert!(importable_json(100, &manifest()));
        assert!(!importable_json(EXPORT_MAX_BYTES + 1, &manifest()));
        let mut newer = manifest();
        newer["version"] = serde_json::json!(2);
        assert!(!importable_json(100, &newer));
        let mut no_memory = manifest();
        no_memory.as_object_mut().unwrap().remove("memory");
        assert!(!importable_json(100, &no_memory));
        let mut many = manifest();
        many["memory"] = Value::Array(
            (0..501)
                .map(|_| serde_json::json!({ "path": "p", "content": "c" }))
                .collect(),
        );
        assert!(!importable_json(100, &many));
        // A wrong-typed color and an unknown avatar set are dropped, not refused.
        let mut caught = manifest();
        caught["bot"]["color"] = serde_json::json!(7);
        caught["bot"]["avatarSet"] = serde_json::json!("sparkly");
        assert!(importable_json(100, &caught));
        // Extra keys anywhere are stripped from the kept JSON.
        let mut extra = manifest();
        extra["bot"]["id"] = serde_json::json!("b1");
        extra["history"] = serde_json::json!([{ "id": "m1" }]);
        assert!(importable_json(100, &extra));
    }

    #[test]
    fn importable_counts_utf16_units() {
        let mut big = manifest();
        big["memory"][0]["content"] = Value::String("a".repeat(999_000));
        assert!(importable_json(1_000_000, &big));
        big["memory"][0]["content"] = Value::String("a".repeat(1_000_000));
        assert!(!importable_json(1_000_000, &big));
        // 500,001 astral characters are 1,000,002 UTF-16 units.
        big["memory"][0]["content"] = Value::String("𝄞".repeat(500_001));
        assert!(!importable_json(2_000_004, &big));
    }

    #[test]
    fn overhead_is_128_plus_twice_the_name() {
        assert_eq!(entry_overhead("ab.json"), 128 + 14);
        assert_eq!(entry_overhead("é.json"), 128 + 2 * 7);
    }
}
