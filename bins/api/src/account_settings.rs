//! Deployment environment settings for the account area (ACC-3
//! M2-M6, M8): read once at start; a bad value refuses the start
//! with the TS env parse messages. `account_settings()` forces
//! the read (called from `AccountPg::new`).
//! TS sources: apps/api/src/env.ts, packages/core/src/messages/
//! attachments.ts, packages/contracts/src/clients/nav-links.ts,
//! packages/adapters/src/runs/labs-env.ts.

use serde_json::{Value, json};

use rakazo_contracts::threads_attachments::{ATTACHMENT_COUNT_CEILING, ATTACHMENT_MAX_BYTES};

/// Deployment-wide values the `me` answer and the preference
/// writes read. `billing` has no service yet (false until the
/// billing area lands); experiments likewise answer false.
pub struct AccountSettings {
    pub deployment_labs: Vec<String>,
    pub max_upload_size_bytes: i64,
    pub max_attachments_per_message: i64,
    pub nav_links: Vec<Value>,
    pub admin_emails: Vec<String>,
    pub mcp_stdio_enabled: bool,
    pub computer_settings_enabled: bool,
    /// The env sandbox provider before any stored admin choice.
    pub sandbox_provider_env: String,
    pub desktop_host_choice: bool,
    pub inbound_origin: Option<String>,
}

/// Read the settings once from the environment; a bad value
/// panics with the TS message (the start is refused). Called from
/// `AccountPg::new`, so each server start reads them once.
pub fn read_account_settings() -> AccountSettings {
    AccountSettings::from_env()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn env_bool(name: &str) -> bool {
    env(name).as_deref() == Some("true")
}

impl AccountSettings {
    fn from_env() -> Self {
        let max_upload_size_bytes = parse_upload_size(env("MAX_UPLOAD_SIZE_MB").as_deref())
            .unwrap_or_else(|message| panic!("{message}"));
        let max_attachments_per_message =
            parse_attachment_count(env("MAX_ATTACHMENTS_PER_MESSAGE").as_deref())
                .unwrap_or_else(|message| panic!("{message}"));
        let nav_links = parse_nav_links(env("RAKAZO_NAV_LINKS").as_deref())
            .unwrap_or_else(|message| panic!("{message}"));
        // TS `deploymentLabsFromEnv`: only `board` has an env knob,
        // and only the exact string "true" turns it on.
        let deployment_labs = if env_bool("TICKET_BOARD_ENABLED") {
            vec!["board".to_owned()]
        } else {
            Vec::new()
        };
        let mcp_commands: Vec<String> = env("MCP_STDIO_ALLOWED_COMMANDS")
            .unwrap_or_default()
            .split(',')
            .map(|part| part.trim().to_owned())
            .filter(|part| !part.is_empty())
            .collect();
        Self {
            deployment_labs,
            max_upload_size_bytes,
            max_attachments_per_message,
            nav_links,
            admin_emails: crate::rpc_bots2::pg_admin_emails(),
            mcp_stdio_enabled: env_bool("MCP_STDIO_ENABLED") && !mcp_commands.is_empty(),
            computer_settings_enabled: env_bool("COMPUTER_SETTINGS_ENABLED"),
            sandbox_provider_env: sandbox_provider_from_env(),
            desktop_host_choice: env("RAKAZO_DESKTOP_STACK_TOKEN")
                .is_some_and(|value| !value.trim().is_empty()),
            inbound_origin: crate::rpc_bots2::pg_published_inbound_origin(),
        }
    }
}

/// TS `uploadSizeFromEnv`: blank keeps the contract default; digits
/// only, from 1 MiB to the safe byte range, else the start error.
pub fn parse_upload_size(raw: Option<&str>) -> Result<i64, String> {
    let raw = raw.map(str::trim).filter(|value| !value.is_empty());
    let Some(raw) = raw else {
        return Ok(ATTACHMENT_MAX_BYTES as i64);
    };
    let digits_only = raw.bytes().all(|byte| byte.is_ascii_digit());
    let mb: i64 = raw.parse().unwrap_or(0);
    // floor((2^53 - 1) / (2 * 1024 * 1024)), TS Number.MAX_SAFE_INTEGER.
    const MAX_MB: i64 = 4_398_046_511_103;
    if !digits_only || !(1..=MAX_MB).contains(&mb) {
        return Err(
            "MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range"
                .into(),
        );
    }
    Ok(mb * 1024 * 1024)
}

/// TS `attachmentCountFromEnv` (`positiveIntFromEnv`, default 10).
pub fn parse_attachment_count(raw: Option<&str>) -> Result<i64, String> {
    let raw = raw.map(str::trim).filter(|value| !value.is_empty());
    let Some(raw) = raw else {
        return Ok(10);
    };
    let digits_only = raw.bytes().all(|byte| byte.is_ascii_digit());
    let parsed: i64 = raw.parse().unwrap_or(0);
    if !digits_only || !(1..=ATTACHMENT_COUNT_CEILING as i64).contains(&parsed) {
        return Err(format!(
            "MAX_ATTACHMENTS_PER_MESSAGE must be an integer from 1 to {ATTACHMENT_COUNT_CEILING}"
        ));
    }
    Ok(parsed)
}

/// TS `resolveSandboxProvider` without the per-kind env bindings
/// (the computers area owns the full table): blank is "none",
/// unset is "docker", anything else is taken as written.
pub(crate) fn sandbox_provider_from_env() -> String {
    match env("SANDBOX_PROVIDER") {
        None => "docker".to_owned(),
        Some(value) if value.trim().is_empty() => "none".to_owned(),
        Some(value) => value.trim().to_owned(),
    }
}

/// Whether a sandbox kind offers a host computer (M6). TS
/// `sandboxKindCapabilities(kind).offersHostComputer` is declared
/// only for `docker` and `local-vm` today (TOOL-20 replaces this
/// two-kind match with the shared table).
pub fn offers_host_computer(provider: &str) -> bool {
    matches!(provider, "docker" | "local-vm")
}

const RESERVED_PREFIXES: &[&str] = &["/app", "/api", "/rpc", "/novnc", "/health"];

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let mut resolved = out.join("/");
    if !resolved.starts_with('/') {
        resolved = format!("/{resolved}");
    }
    if resolved.is_empty() {
        resolved = "/".to_owned();
    }
    if (path.ends_with('/') || path.ends_with("/.") || path.ends_with("/.."))
        && !resolved.ends_with('/')
    {
        resolved.push('/');
    }
    resolved
}

/// TS `routedPathnames` in nav-links.ts: the ways a proxy may route
/// the path — as written (lower-cased), percent-decoded and
/// dot-resolved, and the resolved form with slashes collapsed.
/// `None` when the encoding is malformed or the decoded path is
/// protocol-relative, backslashed or whitespace-bearing.
fn routed_pathnames(pathname: &str) -> Option<Vec<String>> {
    let decoded_raw = percent_decode(pathname)?.to_lowercase().replace(' ', "%20");
    if !decoded_raw.starts_with('/')
        || decoded_raw.starts_with("//")
        || decoded_raw.contains('\\')
        || decoded_raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    let path_only = decoded_raw.split(['?', '#']).next().unwrap_or("");
    let resolved = remove_dot_segments(path_only);
    let mut collapsed = String::with_capacity(resolved.len());
    let mut last_slash = false;
    for ch in resolved.chars() {
        if ch == '/' {
            if last_slash {
                continue;
            }
            last_slash = true;
        } else {
            last_slash = false;
        }
        collapsed.push(ch);
    }
    Some(vec![pathname.to_lowercase(), resolved, collapsed])
}

/// TS `isSameOriginPath`: a same-origin path that frames no
/// app-owned route, however a proxy might route it.
fn is_same_origin_path(path: &str) -> bool {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.chars().any(char::is_whitespace)
    {
        return false;
    }
    let pathname = path.split(['?', '#']).next().unwrap_or(path);
    let Some(pathnames) = routed_pathnames(pathname) else {
        return false;
    };
    !pathnames.iter().any(|candidate| {
        RESERVED_PREFIXES
            .iter()
            .any(|prefix| candidate == prefix || candidate.starts_with(&format!("{prefix}/")))
    })
}

/// TS `parseNavLinks`: at most 10 strict links with unique ids.
/// The start errors keep the TS texts (M4).
pub fn parse_nav_links(raw: Option<&str>) -> Result<Vec<Value>, String> {
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| "RAKAZO_NAV_LINKS must be a JSON array".to_owned())?;
    let invalid = |detail: String| format!("Invalid RAKAZO_NAV_LINKS: {detail}");
    let Some(links) = parsed.as_array() else {
        return Err(invalid("value: expected an array".into()));
    };
    if links.len() > 10 {
        return Err(invalid("value: too many links".into()));
    }
    let mut ids: Vec<&str> = Vec::new();
    let mut out = Vec::with_capacity(links.len());
    for (index, link) in links.iter().enumerate() {
        let fail = |detail: &str| invalid(format!("{index}: {detail}"));
        let Some(object) = link.as_object() else {
            return Err(fail("expected an object"));
        };
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "id" | "label" | "path" | "trusted"))
        {
            return Err(fail("unknown field"));
        }
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 32
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
            .ok_or_else(|| fail("id must match ^[a-z0-9-]{1,32}$"))?;
        if ids.contains(&id) {
            return Err(fail("duplicate id"));
        }
        ids.push(id);
        let label_raw = object
            .get("label")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("label is required"))?;
        let label = label_raw.trim();
        if label.is_empty() || utf16_len(label) > 40 {
            return Err(fail("label must hold between 1 and 40 characters"));
        }
        let path = object
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("path is required"))?;
        if utf16_len(path) > 400 || !is_same_origin_path(path) {
            return Err(fail("path must be a same-origin page path"));
        }
        let trusted = match object.get("trusted") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(fail("trusted must be a boolean")),
        };
        out.push(json!({
            "id": id,
            "label": label,
            "path": path,
            "trusted": trusted,
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_size_matches_ts() {
        assert_eq!(parse_upload_size(None), Ok(10 * 1024 * 1024));
        assert_eq!(parse_upload_size(Some("  ")), Ok(10 * 1024 * 1024));
        assert_eq!(parse_upload_size(Some("2")), Ok(2 * 1024 * 1024));
        assert_eq!(parse_upload_size(Some(" 5 ")), Ok(5 * 1024 * 1024));
        for bad in ["0", "abc", "-1", "1.5", "999999999999999999999"] {
            assert_eq!(
                parse_upload_size(Some(bad)),
                Err("MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn attachment_count_matches_ts() {
        assert_eq!(parse_attachment_count(None), Ok(10));
        assert_eq!(parse_attachment_count(Some("3")), Ok(3));
        assert_eq!(parse_attachment_count(Some("100")), Ok(100));
        for bad in ["0", "101", "abc"] {
            assert_eq!(
                parse_attachment_count(Some(bad)),
                Err("MAX_ATTACHMENTS_PER_MESSAGE must be an integer from 1 to 100".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn nav_links_match_ts() {
        assert_eq!(parse_nav_links(None), Ok(vec![]));
        assert_eq!(parse_nav_links(Some("  ")), Ok(vec![]));
        assert_eq!(
            parse_nav_links(Some("not json")),
            Err("RAKAZO_NAV_LINKS must be a JSON array".into())
        );
        let ok = parse_nav_links(Some(
            r#"[{"id":"docs","label":" Docs ","path":"/docs/help","trusted":true},{"id":"blog","label":"Blog","path":"/blog"}]"#,
        ))
        .unwrap();
        assert_eq!(ok[0]["label"], "Docs", "label trimmed");
        assert_eq!(ok[1]["trusted"], false, "trusted defaults false");
        for bad_path in [
            "/api",
            "/API",
            "/%61pi",
            "/x/..%2fapi",
            "/api/%2f..",
            "/%2fapi",
            "//evil.test/x",
            r"/a\\b",
            "/health",
            "/app/dashboard",
            "/rpc/me",
            "/novnc",
        ] {
            let raw = format!(r#"[{{"id":"x","label":"X","path":"{bad_path}"}}]"#);
            let err = parse_nav_links(Some(&raw)).unwrap_err();
            assert!(
                err.starts_with("Invalid RAKAZO_NAV_LINKS: "),
                "{bad_path}: {err}"
            );
        }
        for good_path in ["/docs", "/apiary", "/x/../docs", "/a%20b", "/docs?x=1"] {
            let raw = format!(r#"[{{"id":"x","label":"X","path":"{good_path}"}}]"#);
            assert!(parse_nav_links(Some(&raw)).is_ok(), "{good_path}");
        }
        // Duplicate ids and unknown keys are refused.
        assert!(
            parse_nav_links(Some(
                r#"[{"id":"x","label":"X","path":"/a"},{"id":"x","label":"Y","path":"/b"}]"#
            ))
            .is_err()
        );
        assert!(
            parse_nav_links(Some(r#"[{"id":"x","label":"X","path":"/a","extra":1}]"#)).is_err()
        );
    }
}
