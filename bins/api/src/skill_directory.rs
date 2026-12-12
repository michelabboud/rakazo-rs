//! TS source: ~/projects/rakazo/apps/api/src/integrations/
//! skill-directory.ts (review M5 slice: `marketplace.skillDirectorySearch`).
//!
//! Bounded, cancellable-by-deadline remote lookup: no redirects, 5 s
//! timeout, 512,000-byte response cap. Entries normalize per TS rules
//! and dedupe by case-insensitive repository keeping the highest
//! install count, capped at 12. Every remote failure maps to the TS
//! `SkillDirectoryUnavailableError` 503 surface.

use std::time::Duration;

use rakazo_contracts::integrations::SkillDirectoryEntry;
use serde_json::Value;

use crate::rpc::RpcError;

const DEFAULT_BASE_URL: &str = "https://skills.sh/api/search";
const RESPONSE_LIMIT: usize = 512_000;
const SEARCH_LIMIT: usize = 12;
const TIMEOUT_MS: u64 = 5_000;

/// Percent-encode one query component (unreserved pass through).
fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn unavailable(message: &str) -> RpcError {
    RpcError {
        code: "SERVICE_UNAVAILABLE",
        message: message.to_string(),
        status: 503,
    }
}

/// TS `GITHUB_REPO` + the `..` exclusion, hand-checked (no regex dep).
fn is_github_repo(repo: &str) -> bool {
    if repo.contains("..") {
        return false;
    }
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let segment = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
    };
    segment(owner) && segment(name)
}

fn normalize_entry(value: &Value) -> Option<SkillDirectoryEntry> {
    let object = value.as_object()?;
    let repo = object
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !is_github_repo(repo) {
        return None;
    }
    let name: String = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(120)
        .collect();
    if name.is_empty() {
        return None;
    }
    let id: String = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| id.chars().take(200).collect())
        .unwrap_or_else(|| repo.to_string());
    let installs = match object.get("installs").and_then(Value::as_f64) {
        Some(raw) if raw.is_finite() && raw > 0.0 => raw.floor() as i64,
        _ => 0,
    };
    Some(SkillDirectoryEntry {
        id,
        name,
        source: format!("https://github.com/{}", repo.to_lowercase()),
        repository: repo.to_string(),
        installs,
    })
}

#[derive(Clone, Debug)]
pub struct SkillDirectoryService {
    base_url: String,
}

impl Default for SkillDirectoryService {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
        }
    }
}

impl SkillDirectoryService {
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
        }
    }

    /// TS `searchSkillDirectory`: trimmed query under 2 chars returns
    /// no results without a request (route schema 400s first in the
    /// served router; the service mirrors TS regardless).
    pub async fn search(&self, query: &str) -> Result<Vec<SkillDirectoryEntry>, RpcError> {
        let query = query.trim();
        if query.chars().count() < 2 {
            return Ok(Vec::new());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| unavailable("Skill directory search failed"))?;
        let url = format!(
            "{}?q={}&limit={}",
            self.base_url,
            percent_encode(query),
            SEARCH_LIMIT
        );
        let response = client
            .get(&url)
            .header("accept", "application/json")
            .timeout(Duration::from_millis(TIMEOUT_MS))
            .send()
            .await
            .map_err(|_| unavailable("Skill directory search failed"))?;
        let status = response.status();
        if status.is_redirection() {
            return Err(unavailable("Skill directory redirects are not allowed"));
        }
        if !status.is_success() {
            return Err(unavailable(&format!(
                "Skill directory returned HTTP {}",
                status.as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > RESPONSE_LIMIT as u64)
        {
            return Err(unavailable("Skill directory response is too large"));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| unavailable("Skill directory search failed"))?;
        if bytes.len() > RESPONSE_LIMIT {
            return Err(unavailable("Skill directory response is too large"));
        }
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|_| unavailable("Skill directory returned an invalid response"))?;
        let Some(items) = payload.get("skills").and_then(Value::as_array) else {
            return Err(unavailable("Skill directory returned an invalid response"));
        };
        // Dedupe by lowercase repository, highest installs wins,
        // first-seen order preserved (TS Map semantics).
        let mut order: Vec<String> = Vec::new();
        let mut best: std::collections::HashMap<String, SkillDirectoryEntry> =
            std::collections::HashMap::new();
        for item in items {
            let Some(entry) = normalize_entry(item) else {
                continue;
            };
            let key = entry.repository.to_lowercase();
            match best.get(&key) {
                None => {
                    order.push(key.clone());
                    best.insert(key, entry);
                }
                Some(existing) if entry.installs > existing.installs => {
                    best.insert(key, entry);
                }
                _ => {}
            }
        }
        Ok(order
            .into_iter()
            .filter_map(|key| best.remove(&key))
            .take(SEARCH_LIMIT)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// One-shot stub answering `response` verbatim; returns base URL
    /// and the recorded request head.
    async fn stub(response: String) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let seen = Arc::clone(&recorded);
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    socket.write_all(response.as_bytes()).await.ok();
                    socket.flush().await.ok();
                });
            }
        });
        (format!("http://127.0.0.1:{port}/api/search"), seen)
    }

    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn normalizes_dedupes_by_repo_and_caps_at_twelve() {
        let mut skills = String::from("[");
        // Duplicate repo in mixed case: higher installs must win.
        skills.push_str("{\"id\":\"a\",\"name\":\" Alpha \",\"source\":\"Owner/Repo\",\"installs\":10},");
        skills.push_str("{\"id\":\"b\",\"name\":\"Alpha Again\",\"source\":\"owner/repo\",\"installs\":42},");
        skills.push_str("{\"name\":\"bad repo\",\"source\":\"../evil\",\"installs\":99},");
        skills.push_str("{\"name\":\" no repo \",\"installs\":5},");
        for i in 0..11 {
            skills.push_str(&format!(
                "{{\"id\":\"s{i}\",\"name\":\"Skill {i}\",\"source\":\"org/s{i}\",\"installs\":{i}}},"
            ));
        }
        skills.push_str("{\"id\":\"last\",\"name\":\"Tail\",\"source\":\"org/last\",\"installs\":1}");
        skills.push(']');
        let body = format!("{{\"skills\":{skills}}}");
        let (base, seen) = stub(http_response("200 OK", &body)).await;
        let svc = SkillDirectoryService::with_base_url(base);
        let results = svc.search("alpha").await.unwrap();
        assert_eq!(results.len(), 12);
        let alpha = results
            .iter()
            .find(|e| e.repository.eq_ignore_ascii_case("owner/repo"))
            .expect("alpha present");
        assert_eq!(alpha.installs, 42, "highest installs kept");
        assert_eq!(alpha.source, "https://github.com/owner/repo");
        assert_eq!(alpha.name, "Alpha Again");
        let head = seen.lock().unwrap()[0].clone();
        assert!(head.contains("q=alpha"), "{head}");
        assert!(head.contains("limit=12"), "{head}");
    }

    #[tokio::test]
    async fn short_query_returns_empty_without_request() {
        let (base, seen) = stub(http_response("200 OK", "{}")).await;
        let svc = SkillDirectoryService::with_base_url(base);
        assert!(svc.search(" x ").await.unwrap().is_empty());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn redirect_and_http_and_malformed_are_503() {
        let (base, _seen) = stub(http_response("302 Found", "")).await;
        let err = SkillDirectoryService::with_base_url(base)
            .search("alpha")
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert!(err.message.contains("redirect"), "{}", err.message);

        let (base, _seen) = stub(http_response("500 Internal Server Error", "{}")).await;
        let err = SkillDirectoryService::with_base_url(base)
            .search("alpha")
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert!(err.message.contains("HTTP 500"), "{}", err.message);

        let (base, _seen) = stub(http_response("200 OK", "not json")).await;
        let err = SkillDirectoryService::with_base_url(base)
            .search("alpha")
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert!(err.message.contains("invalid response"), "{}", err.message);

        let (base, _seen) = stub(http_response("200 OK", "{\"nope\":[]}")).await;
        let err = SkillDirectoryService::with_base_url(base)
            .search("alpha")
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
    }
}
