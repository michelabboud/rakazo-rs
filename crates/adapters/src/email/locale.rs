//! The language of an email (ACC-21 L1-L5): matching a saved
//! language or an `Accept-Language` header to one of the 19
//! email languages, the catalogs, and the greeting.
//! TS sources: `packages/auth/src/email.tsx` (`emailLocale`,
//! `emailText`, `greeting`, `CATALOGS`),
//! `packages/core/src/locale/ui-locale.ts` (`matchUiLocale`),
//! `packages/core/src/locale/translate.ts`,
//! `packages/core/src/locale/text-direction.ts`.

use std::collections::HashMap;
use std::sync::OnceLock;

use rakazo_auth::social::display_name;

/// The app languages emails are written in (`EMAIL_LOCALES`).
pub const EMAIL_LOCALES: [&str; 19] = [
    "en", "ar", "de", "es", "fr", "he", "hi", "id", "it", "ja", "ko", "nl", "pl", "pt-BR", "ru",
    "tr", "uk", "zh-CN", "zh-TW",
];

const CATALOGS: [(&str, &str); 18] = [
    ("ar", include_str!("locales/ar.json")),
    ("de", include_str!("locales/de.json")),
    ("es", include_str!("locales/es.json")),
    ("fr", include_str!("locales/fr.json")),
    ("he", include_str!("locales/he.json")),
    ("hi", include_str!("locales/hi.json")),
    ("id", include_str!("locales/id.json")),
    ("it", include_str!("locales/it.json")),
    ("ja", include_str!("locales/ja.json")),
    ("ko", include_str!("locales/ko.json")),
    ("nl", include_str!("locales/nl.json")),
    ("pl", include_str!("locales/pl.json")),
    ("pt-BR", include_str!("locales/pt-BR.json")),
    ("ru", include_str!("locales/ru.json")),
    ("tr", include_str!("locales/tr.json")),
    ("uk", include_str!("locales/uk.json")),
    ("zh-CN", include_str!("locales/zh-CN.json")),
    ("zh-TW", include_str!("locales/zh-TW.json")),
];

fn catalogs() -> &'static HashMap<&'static str, HashMap<String, String>> {
    static MAP: OnceLock<HashMap<&'static str, HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        CATALOGS
            .iter()
            .map(|(locale, json)| {
                let parsed: HashMap<String, String> =
                    serde_json::from_str(json).unwrap_or_default();
                (*locale, parsed)
            })
            .collect()
    })
}

/// The catalog candidate for a tag (L2, `uiLocaleCandidate`).
fn locale_candidate(raw: &str) -> String {
    let normalized = raw.trim().to_lowercase().replace('_', "-");
    if normalized == "pt" || normalized.starts_with("pt-") {
        return "pt-BR".to_string();
    }
    if normalized == "es" || normalized.starts_with("es-") {
        return "es".to_string();
    }
    if normalized == "iw" || normalized.starts_with("iw-") {
        return "he".to_string();
    }
    if normalized == "in" || normalized.starts_with("in-") {
        return "id".to_string();
    }
    let mut parts = normalized.split('-');
    let language = parts.next().unwrap_or("");
    let script_or_region = parts.next().unwrap_or("");
    if language == "zh" {
        if matches!(script_or_region, "hant" | "tw" | "hk" | "mo") {
            return "zh-TW".to_string();
        }
        return "zh-CN".to_string();
    }
    language.to_string()
}

/// Match a saved language to an email language (L2).
pub fn match_ui_locale(raw: Option<&str>) -> &'static str {
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return "en";
    };
    let candidate = locale_candidate(raw);
    CATALOGS
        .iter()
        .find(|(locale, _)| *locale == candidate)
        .map(|(locale, _)| *locale)
        .unwrap_or("en")
}

/// One `Accept-Language` part against the TS pattern
/// (`^([a-z]{1,8}(?:[-_][a-z0-9]{1,8})*|\*)(?:\s*;\s*q\s*=\s*(0(?:\.\d{0,3})?|1(?:\.0{0,3})?))?$`, case-insensitive):
/// the tag and its quality (1 when no `q`).
fn language_part(part: &str) -> Option<(&str, f64)> {
    let part = part.trim();
    let mut segments = part.split(';');
    let tag = segments.next()?.trim();
    if !valid_tag(tag) {
        return None;
    }
    let mut quality = 1.0f64;
    for segment in segments {
        let segment = segment.trim();
        let rest = segment.strip_prefix('q')?.trim_start();
        let value = rest.strip_prefix('=')?.trim();
        quality = parse_quality(value)?;
    }
    Some((tag, quality))
}

fn valid_tag(tag: &str) -> bool {
    if tag == "*" {
        return true;
    }
    let mut subtags = tag.split(['-', '_']);
    let Some(first) = subtags.next() else {
        return false;
    };
    if first.is_empty() || first.len() > 8 || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    subtags.all(|sub| {
        !sub.is_empty() && sub.len() <= 8 && sub.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn parse_quality(value: &str) -> Option<f64> {
    // `0`, `0.` + up to 3 digits, `1`, `1.` + up to 3 zeros.
    let ok = match value {
        "0" | "1" => true,
        _ => {
            let (whole, frac) = value.split_once('.')?;
            frac.len() <= 3
                && frac.bytes().all(|b| b.is_ascii_digit())
                && match whole {
                    "0" => true,
                    "1" => frac.bytes().all(|b| b == b'0'),
                    _ => false,
                }
        }
    };
    if ok { value.parse().ok() } else { None }
}

/// The language to write an email in (L1, L3): the saved one
/// when it matches, else the header's best supported language,
/// else English. `en` counts only when really asked for.
pub fn email_locale(saved: Option<&str>, accept_language: Option<&str>) -> String {
    if let Some(saved) = saved.filter(|value| !value.is_empty()) {
        return match_ui_locale(Some(saved)).to_string();
    }
    let mut best_locale = "en";
    let mut best_quality = 0.0f64;
    if let Some(header) = accept_language {
        for part in header.split(',') {
            let Some((tag, quality)) = language_part(part) else {
                continue;
            };
            if quality <= best_quality {
                continue;
            }
            let lower = tag.to_ascii_lowercase();
            let is_english = lower == "en" || lower.starts_with("en-") || lower.starts_with("en_");
            let locale: &str = if is_english {
                "en"
            } else {
                match_ui_locale(Some(tag))
            };
            if locale == "en" && !is_english {
                continue;
            }
            best_locale = locale;
            best_quality = quality;
        }
    }
    best_locale.to_string()
}

/// A sentence of the catalog, else the English sentence itself,
/// with `{name}` placeholders filled (L4); an unknown
/// placeholder stays as written.
pub fn translate(locale: &str, text: &str, values: &[(&str, &str)]) -> String {
    let template = catalogs()
        .get(locale)
        .and_then(|catalog| catalog.get(text))
        .map_or(text, String::as_str);
    if values.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let key = &after[..close];
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            out.push_str(&rest[..=open]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..open]);
        match values.iter().find(|(name, _)| *name == key) {
            Some((_, value)) => out.push_str(value),
            None => {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// `Hi {name},` with the display name, `Hi there,` when empty (L5).
pub fn greeting(locale: &str, name: &str) -> String {
    let shown = display_name(Some(name), "");
    if shown.is_empty() {
        translate(locale, "Hi there,", &[])
    } else {
        translate(locale, "Hi {name},", &[("name", shown.as_str())])
    }
}

/// `rtl` for Arabic-script and Hebrew locales, else `ltr`.
pub fn text_direction(locale: &str) -> &'static str {
    let lower = locale.to_ascii_lowercase();
    for language in ["ar", "fa", "he", "ur"] {
        if lower == language || lower.starts_with(&format!("{language}-")) {
            return "rtl";
        }
    }
    "ltr"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_table() {
        // Plan test 6 (L2 rows).
        assert_eq!(match_ui_locale(Some("de-DE")), "de");
        assert_eq!(match_ui_locale(Some("zh-Hans-TW")), "zh-CN");
        assert_eq!(match_ui_locale(Some("zh-Hant-TW")), "zh-TW");
        assert_eq!(match_ui_locale(Some("es-419")), "es");
        assert_eq!(match_ui_locale(Some("iw")), "he");
        assert_eq!(match_ui_locale(Some("in")), "id");
        assert_eq!(match_ui_locale(Some("pt")), "pt-BR");
        assert_eq!(match_ui_locale(Some(" PT_br ")), "pt-BR");
        assert_eq!(match_ui_locale(Some("xx")), "en");
        assert_eq!(match_ui_locale(None), "en");
        assert_eq!(match_ui_locale(Some("")), "en");
    }

    #[test]
    fn header_quality_table() {
        // Plan test 6 (L3 rows).
        assert_eq!(email_locale(None, Some("xx, fr;q=0.5")), "fr");
        assert_eq!(email_locale(None, Some("*")), "en");
        assert_eq!(email_locale(None, Some("en;q=0, de;q=0.1")), "de");
        assert_eq!(
            email_locale(None, Some("en;q=0.8, de;q=0.8")),
            "en",
            "first wins a tie"
        );
        assert_eq!(email_locale(None, Some("de;q=0.8, en;q=0.9")), "en");
        assert_eq!(
            email_locale(None, Some("fr;q=2, de")),
            "de",
            "broken part skipped"
        );
        assert_eq!(email_locale(None, Some("es-MX, es;q=0.9")), "es");
        assert_eq!(email_locale(None, Some("not a tag!, de;q=0.5")), "de");
        assert_eq!(
            email_locale(Some("de"), Some("fr")),
            "de",
            "saved wins over headers"
        );
        assert_eq!(
            email_locale(Some("xx"), Some("fr")),
            "en",
            "unmatched saved: headers not asked"
        );
        assert_eq!(email_locale(None, None), "en");
    }

    #[test]
    fn catalogs_share_one_key_set() {
        let reference: Vec<&String> = {
            let de = &catalogs()["de"];
            let mut keys: Vec<&String> = de.keys().collect();
            keys.sort();
            keys
        };
        for (locale, catalog) in catalogs().iter() {
            let mut keys: Vec<&String> = catalog.keys().collect();
            keys.sort();
            assert_eq!(keys, reference, "{locale} keys differ");
        }
        assert_eq!(catalogs().len(), 18);
    }

    #[test]
    fn translate_and_greeting() {
        assert_eq!(
            translate("de", "Hi {name},", &[("name", "Ada")]),
            "Hallo Ada,"
        );
        assert_eq!(translate("de", "Hi {name},", &[]), "Hallo {name},");
        assert_eq!(translate("en", "Hi {name},", &[("name", "Ada")]), "Hi Ada,");
        assert_eq!(greeting("en", "  Ada  "), "Hi Ada,");
        assert_eq!(greeting("en", "   "), "Hi there,");
        assert_eq!(greeting("de", ""), "Hallo,");
        assert_eq!(text_direction("ar"), "rtl");
        assert_eq!(text_direction("he-IL"), "rtl");
        assert_eq!(text_direction("de"), "ltr");
    }
}
