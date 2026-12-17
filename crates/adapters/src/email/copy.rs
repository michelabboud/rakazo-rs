//! Deployment-supplied lifecycle copy (ACC-21 D1-D4, K1):
//! five JSON files, one per email kind, each locale → key →
//! text, read once per process and reported on first load.
//! TS sources: `packages/auth/src/email-copy/deployment-copy.ts`,
//! `validate.ts`, `email-keys.ts`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use super::locale::EMAIL_LOCALES;

/// One lifecycle email's wording kind (K1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmailCopyId {
    Welcome,
    Referral,
    ModelCredit,
    AgentImport,
    PluginApproved,
}

impl EmailCopyId {
    pub fn file_stem(&self) -> &'static str {
        match self {
            EmailCopyId::Welcome => "welcome",
            EmailCopyId::Referral => "referral",
            EmailCopyId::ModelCredit => "model-credit",
            EmailCopyId::AgentImport => "agent-import",
            EmailCopyId::PluginApproved => "plugin-approved",
        }
    }

    /// The keys and their placeholders (`EMAIL_COPY_KEYS`).
    pub fn keys(&self) -> &'static [(&'static str, &'static [&'static str])] {
        match self {
            EmailCopyId::Welcome => &[
                ("subject", &[]),
                ("intro", &[]),
                ("appsTitle", &[]),
                ("apps", &["platforms"]),
                ("communityTitle", &[]),
                ("community", &["discord"]),
                ("starTitle", &[]),
                ("star", &["star"]),
                ("starLink", &[]),
                ("closing", &[]),
                ("signature", &[]),
            ],
            EmailCopyId::Referral => &[
                ("subject", &[]),
                ("body", &["weeks"]),
                ("link", &[]),
                ("afterLink", &[]),
                ("signature", &[]),
            ],
            EmailCopyId::ModelCredit => &[
                ("subject", &[]),
                ("intro", &[]),
                ("button", &[]),
                ("connect", &[]),
            ],
            EmailCopyId::AgentImport => &[
                ("subject", &[]),
                ("intro", &["assistants"]),
                ("other", &[]),
                ("button", &[]),
            ],
            EmailCopyId::PluginApproved => &[
                ("subject", &["plugin_name"]),
                ("thanks", &["plugin_name"]),
                ("about", &[]),
                ("request", &[]),
                ("placement", &[]),
                ("promptIntro", &[]),
                ("prompt", &["plugin_name", "rakazo_integration_url"]),
                ("share", &["x", "linkedin"]),
                ("sharePost", &["plugin_name"]),
                ("badge", &[]),
            ],
        }
    }
}

/// locale → key → text with `{placeholders}` unfilled.
pub type CopyByLocale = HashMap<String, HashMap<String, String>>;

/// What one file's load found (D3's report).
#[derive(Debug, Default)]
pub struct CopyReport {
    pub complete: bool,
    pub problems: Vec<String>,
    pub unused: Vec<String>,
}

/// The `{word}` placeholders of a text, in first-seen order.
fn placeholders(text: &str) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let key = &after[..close];
        if !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && seen.insert(key)
        {
            out.push(key.to_string());
        }
        rest = &after[close + 1..];
    }
    out
}

/// Validate and keep one copy file (D2, TS `readCopyFile`):
/// a text of the wrong type reports and is left out; a
/// placeholder mismatch reports but the text stays.
pub fn read_copy_file(
    id: EmailCopyId,
    locales: &[&str],
    file: Option<&serde_json::Value>,
) -> (CopyByLocale, CopyReport) {
    let file_name = format!("{}.json", id.file_stem());
    let mut report = CopyReport {
        complete: true,
        ..Default::default()
    };
    let mut by_locale: CopyByLocale = HashMap::new();
    let Some(serde_json::Value::Object(document)) = file else {
        report
            .problems
            .push(format!("{file_name} is not JSON objects by locale"));
        report.complete = false;
        return (by_locale, report);
    };
    for locale in locales {
        let Some(serde_json::Value::Object(texts)) = document.get(*locale) else {
            report.problems.push(format!(
                "{file_name}: {locale} is missing or not a JSON object"
            ));
            report.complete = false;
            continue;
        };
        let mut kept: HashMap<String, String> = HashMap::new();
        for (key, expected) in id.keys() {
            let Some(text) = texts.get(*key).and_then(serde_json::Value::as_str) else {
                report.problems.push(format!(
                    "{file_name}: {locale}.{key} is missing or not a string"
                ));
                report.complete = false;
                continue;
            };
            let used = placeholders(text);
            for used_key in &used {
                if !expected.contains(&used_key.as_str()) {
                    report.problems.push(format!(
                        "{file_name}: {locale}.{key} has placeholder {{{used_key}}} the {} email does not use",
                        id.file_stem()
                    ));
                    report.complete = false;
                }
            }
            for expected_key in *expected {
                if !used.iter().any(|u| u == expected_key) {
                    report.problems.push(format!(
                        "{file_name}: {locale}.{key} is missing placeholder {{{expected_key}}}"
                    ));
                    report.complete = false;
                }
            }
            kept.insert((*key).to_string(), text.to_string());
        }
        by_locale.insert((*locale).to_string(), kept);
    }
    // Locales nobody reads are reported as unused (D2).
    for present in document.keys() {
        if !locales.contains(&present.as_str()) {
            report.unused.push(present.clone());
        }
    }
    if !report.unused.is_empty() {
        report.complete = false;
    }
    (by_locale, report)
}

/// The deployment copy reader (D1): one lazy reader per
/// deployment directory, each file read once and reported once.
pub struct EmailCopy {
    dir: Option<PathBuf>,
    cache: Mutex<HashMap<EmailCopyId, Arc<(CopyByLocale, bool)>>>,
}

impl EmailCopy {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// From `EMAIL_COPY_DIR` (unset or blank: no directory).
    pub fn from_env() -> Self {
        let dir = std::env::var("EMAIL_COPY_DIR")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self::new(dir)
    }

    fn load(&self, id: EmailCopyId) -> Arc<(CopyByLocale, bool)> {
        if let Some(hit) = self.cache.lock().unwrap().get(&id) {
            return hit.clone();
        }
        let file = self.dir.as_ref().and_then(|dir| {
            let path = dir.join(format!("{}.json", id.file_stem()));
            std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        });
        let (by_locale, report) = read_copy_file(id, &EMAIL_LOCALES, file.as_ref());
        // D4: once per mail, with the problems attributed.
        let joined = report.problems.join("; ");
        if report.problems.is_empty() {
            tracing::info!(
                email.kind = id.file_stem(),
                email_copy.file = format!("{}.json", id.file_stem()),
                email_copy.complete = report.complete,
                email_copy.unused = report.unused.join(", "),
                "deployment mail copy loaded"
            );
        } else {
            tracing::warn!(
                email.kind = id.file_stem(),
                email_copy.file = format!("{}.json", id.file_stem()),
                email_copy.complete = report.complete,
                email_copy.problems = %joined,
                email_copy.unused = report.unused.join(", "),
                "deployment mail copy loaded"
            );
        }
        let loaded = Arc::new((by_locale, report.complete));
        self.cache.lock().unwrap().insert(id, loaded.clone());
        loaded
    }

    /// Whether the file for this mail is complete (D3).
    pub fn available(&self, id: EmailCopyId) -> bool {
        self.load(id).1
    }

    /// One text with its placeholders filled (D3).
    pub fn text(
        &self,
        id: EmailCopyId,
        locale: &str,
        key: &str,
        values: &[(&str, &str)],
    ) -> Result<String, String> {
        let (by_locale, _) = &*self.load(id);
        let text = by_locale
            .get(locale)
            .and_then(|texts| texts.get(key))
            .ok_or_else(|| {
                format!(
                    "The {} email has no {} copy in {}.json for key {}",
                    id.file_stem(),
                    locale,
                    id.file_stem(),
                    key
                )
            })?;
        let mut out = text.clone();
        for (name, value) in values {
            out = out.replace(&format!("{{{name}}}"), value);
        }
        Ok(out)
    }
}

static DEPLOYMENT_COPY: OnceLock<Arc<EmailCopy>> = OnceLock::new();

/// The process-wide deployment copy reader (D1).
pub fn deployment_copy() -> Arc<EmailCopy> {
    DEPLOYMENT_COPY
        .get_or_init(|| Arc::new(EmailCopy::from_env()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validation_reports_and_keeps() {
        let file = json!({
            "de": {
                "subject": "Hallo{unknown}", "intro": 3, "apps": "{platforms}",
                "extraKey": "ignored",
            },
            "xx": { "subject": "s" },
        });
        let (by_locale, report) = read_copy_file(EmailCopyId::Welcome, &["de", "fr"], Some(&file));
        assert!(!report.complete);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("de.subject has placeholder {unknown}")),
            "{:?}",
            report.problems
        );
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("de.intro is missing or not a string"))
        );
        assert!(
            !report
                .problems
                .iter()
                .any(|p| p.contains("de.apps is missing placeholder {platforms}")),
            "apps has its placeholder"
        );
        assert!(report.problems.iter().any(|p| p.contains("fr is missing")));
        assert_eq!(report.unused, ["xx"]);
        // Kept despite the placeholder problem; dropped for wrong type.
        assert_eq!(by_locale["de"]["subject"], "Hallo{unknown}");
        assert!(!by_locale["de"].contains_key("intro"));
    }

    #[test]
    fn missing_file_and_text_errors() {
        let (by_locale, report) = read_copy_file(EmailCopyId::Welcome, &["en"], None);
        assert!(by_locale.is_empty());
        assert_eq!(
            report.problems,
            ["welcome.json is not JSON objects by locale"]
        );
        let copy = EmailCopy::new(None);
        assert!(!copy.available(EmailCopyId::Welcome));
        let error = copy
            .text(EmailCopyId::Welcome, "de", "subject", &[])
            .unwrap_err();
        assert_eq!(
            error,
            "The welcome email has no de copy in welcome.json for key subject"
        );
    }
}
