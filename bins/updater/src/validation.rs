//! TS sources:
//! - ~/projects/rakazo/packages/core/src/deployment/self-update.ts
//!   (`normalizeRepoUrl`, `normalizeUpdateBranch`, `repoIdentity`,
//!   `isOfficialRepoUrl`, `isGitCommit`, `parseGitStatusPorcelain`)
//! - ~/projects/rakazo/packages/core/src/deployment/compose-update.ts
//!   (`validateUpdateRequest`)
//!
//! The sidecar re-validates every update request at its own boundary: it
//! holds the Docker socket, so a repository URL or branch must never be able
//! to smuggle a second argument into a git or Compose command line.

use serde_json::Value;

pub const OFFICIAL_REPO_URL: &str = "https://github.com/elie222/rakazo";
const OFFICIAL_REPO_URLS: &[&str] = &[OFFICIAL_REPO_URL, "https://github.com/rakazobot/rakazo"];
pub const DEFAULT_UPDATE_REMOTE: &str = "origin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Main,
    Stable,
}

impl UpdateChannel {
    // Parity with the TS string union; used by callers rendering channels.
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Main => "main",
            UpdateChannel::Stable => "stable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRequest {
    pub repo_url: String,
    pub branch: String,
    pub official: bool,
    pub channel: UpdateChannel,
}

fn has_unsafe_character(value: &str) -> bool {
    value
        .chars()
        .any(|ch| (ch as u32) <= 0x20 || (ch as u32) == 0x7f)
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-')
}

fn normalize_repo_path(raw: &str) -> Option<String> {
    let segments: Vec<&str> = raw
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    if segments
        .iter()
        .any(|segment| !is_safe_path_segment(segment) || *segment == "." || *segment == "..")
    {
        return None;
    }
    Some(segments.join("/"))
}

/// Parses an scp-like remote (`user@host:path`). Returns user, host, path.
fn parse_scp_like(value: &str) -> Option<(String, String, String)> {
    let (user, rest) = value.split_once('@')?;
    if user.is_empty()
        || !user
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    let (host, path) = rest.split_once(':')?;
    if host.is_empty()
        || path.contains(':')
        || !host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    Some((user.to_string(), host.to_string(), path.to_string()))
}

struct UrlParts {
    scheme: String,
    username: String,
    password: String,
    hostname: String,
    port: Option<u16>,
    path: String,
    has_query_or_fragment: bool,
}

/// Minimal `https://` / `ssh://` URL split covering the shapes git remotes
/// take. Error text mirrors the TS `new URL` rejection site.
fn parse_url(value: &str) -> Result<UrlParts, String> {
    let enter = "Enter an https:// or ssh:// git URL.".to_string();
    let (scheme_raw, rest) = value.split_once("://").ok_or_else(|| enter.clone())?;
    if scheme_raw.is_empty()
        || !scheme_raw
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
        || !scheme_raw
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return Err(enter);
    }
    let scheme = scheme_raw.to_lowercase();
    // Query/fragment live after the authority; a `#` or `?` in the raw text
    // past the scheme marks one (matching the TS `url.search`/`url.hash`
    // non-empty checks, where a bare trailing `?`/`#` stays empty).
    let has_query_or_fragment = match rest.find('#') {
        Some(at) => !rest[at + 1..].is_empty(),
        None => match rest.find('?') {
            Some(at) => !rest[at + 1..].is_empty(),
            None => false,
        },
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = if authority_end < rest.len() {
        &rest[authority_end..]
    } else {
        ""
    };
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let (username, password) = match userinfo {
        Some(info) => match info.split_once(':') {
            Some((user, pass)) => (user.to_string(), pass.to_string()),
            None => (info.to_string(), String::new()),
        },
        None => (String::new(), String::new()),
    };
    let (hostname, port) = if hostport.starts_with('[') {
        let close = hostport.find(']').ok_or_else(|| enter.clone())?;
        let host = hostport[..=close].to_lowercase();
        let after = &hostport[close + 1..];
        if after.is_empty() {
            (host, None)
        } else if let Some(port_text) = after.strip_prefix(':') {
            (
                host,
                Some(parse_port(port_text).ok_or_else(|| enter.clone())?),
            )
        } else {
            return Err(enter);
        }
    } else if let Some((host, port_text)) = hostport.rsplit_once(':') {
        if host.contains(':') {
            return Err(enter);
        }
        (
            host.to_lowercase(),
            Some(parse_port(port_text).ok_or_else(|| enter.clone())?),
        )
    } else {
        (hostport.to_lowercase(), None)
    };
    Ok(UrlParts {
        scheme,
        username,
        password,
        hostname,
        port,
        path: path.to_string(),
        has_query_or_fragment,
    })
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Accepts only unambiguous https and ssh git remotes. Anything that could
/// be read as a git option, a local path, or a plaintext transport is
/// refused rather than normalized into something plausible.
pub fn normalize_repo_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("A repository URL is required.".to_string());
    }
    if trimmed.chars().count() > 400 {
        return Err("That repository URL is too long.".to_string());
    }
    if has_unsafe_character(trimmed) {
        return Err("A repository URL cannot contain spaces or control characters.".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("A repository URL cannot start with a dash.".to_string());
    }

    if let Some((user, host, raw_path)) = parse_scp_like(trimmed) {
        return match normalize_repo_path(&raw_path) {
            Some(path) => Ok(format!("{user}@{host}:{path}")),
            None => Err("That does not look like a git repository path.".to_string()),
        };
    }

    let url = parse_url(trimmed)?;
    if url.scheme != "https" && url.scheme != "ssh" {
        return Err("Only https:// and ssh:// git remotes are allowed.".to_string());
    }
    if url.hostname.is_empty() {
        return Err("That URL has no host.".to_string());
    }
    if !url.password.is_empty() || (url.scheme == "https" && !url.username.is_empty()) {
        return Err("Do not put credentials in the repository URL.".to_string());
    }
    if url.scheme == "ssh" && !url.username.is_empty() && !is_safe_path_segment(&url.username) {
        return Err("That SSH username has unsupported characters.".to_string());
    }
    if url.has_query_or_fragment {
        return Err("A repository URL cannot carry a query string or fragment.".to_string());
    }
    let path = normalize_repo_path(&url.path)
        .ok_or_else(|| "That does not look like a git repository path.".to_string())?;
    let credentials = if url.username.is_empty() {
        String::new()
    } else {
        format!("{}@", url.username)
    };
    // `new URL` drops default ports (443 for https, 22 for ssh).
    let port = match url.port {
        Some(443) if url.scheme == "https" => String::new(),
        Some(22) if url.scheme == "ssh" => String::new(),
        Some(port) => format!(":{port}"),
        None => String::new(),
    };
    Ok(format!(
        "{}://{}{}{}{}/{}",
        url.scheme, credentials, url.hostname, port, "", path
    ))
}

/// `github.com/elie222/rakazo` for every spelling of the same remote.
pub fn repo_identity(url: &str) -> Option<String> {
    let normalized = normalize_repo_url(url).ok()?;
    let (host, path) = if let Some((_, host, path)) = parse_scp_like(&normalized) {
        (host, path)
    } else {
        let parts = parse_url(&normalized).ok()?;
        let path = parts.path.trim_start_matches('/').to_string();
        (parts.hostname, path)
    };
    let path = path.strip_suffix(".git").unwrap_or(&path);
    Some(format!("{host}/{path}").to_lowercase())
}

pub fn is_official_repo_url(url: &str) -> bool {
    let Some(identity) = repo_identity(url) else {
        return false;
    };
    OFFICIAL_REPO_URLS
        .iter()
        .any(|official| repo_identity(official).as_deref() == Some(identity.as_str()))
}

pub fn normalize_update_branch(input: &str) -> Result<String, String> {
    let branch = input.trim();
    let reject = || "That branch name has characters git rejects.".to_string();
    if branch.is_empty() {
        return Err("A branch name is required.".to_string());
    }
    if branch.chars().count() > 200 {
        return Err("That branch name is too long.".to_string());
    }
    if has_unsafe_character(branch)
        || branch
            .chars()
            .any(|ch| matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return Err(reject());
    }
    if branch.starts_with('-') {
        return Err("A branch name cannot start with a dash.".to_string());
    }
    if branch.contains("..") || branch.contains("@{") {
        return Err(reject());
    }
    if branch == "@"
        || branch.ends_with('.')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("//")
        || branch
            .split('/')
            .any(|component| component.starts_with('.') || component.ends_with(".lock"))
    {
        return Err(reject());
    }
    Ok(branch.to_string())
}

pub fn is_git_commit(value: &str) -> bool {
    let trimmed = value.trim();
    (40..=64).contains(&trimmed.chars().count())
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PorcelainStatus {
    pub clean: bool,
    pub changed: Vec<String>,
}

/// Reads `git status --porcelain --untracked-files=no`.
pub fn parse_git_status_porcelain(stdout: &str) -> PorcelainStatus {
    let changed: Vec<String> = stdout
        .split('\n')
        .map(|line| line.trim_end())
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().skip(3).collect::<String>().trim().to_string())
        .filter(|path| !path.is_empty())
        .collect();
    PorcelainStatus {
        clean: changed.is_empty(),
        changed,
    }
}

/// Re-validates an untrusted request body at the sidecar boundary. `input`
/// is the raw JSON value; a missing key differs from a present `null`,
/// mirroring the TS `!== undefined` checks.
pub fn validate_update_request(input: &Value) -> Result<UpdateRequest, String> {
    let get = |key: &str| input.as_object().and_then(|obj| obj.get(key));
    let repo_url = get("repoUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "A repository URL is required.".to_string())?;
    let branch = get("branch")
        .and_then(Value::as_str)
        .ok_or_else(|| "A branch is required.".to_string())?;
    let channel = match get("channel") {
        None => UpdateChannel::Stable,
        Some(value) => match value.as_str() {
            Some("main") => UpdateChannel::Main,
            Some("stable") => UpdateChannel::Stable,
            _ => {
                return Err("Update channel must be \"main\" or \"stable\".".to_string());
            }
        },
    };
    let repo_url = normalize_repo_url(repo_url)?;
    let branch = normalize_update_branch(branch)?;
    let official = is_official_repo_url(&repo_url);
    Ok(UpdateRequest {
        repo_url,
        branch,
        official,
        channel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repo_url_accepts_https_ssh_and_scp_shapes() {
        assert_eq!(
            normalize_repo_url("https://github.com/elie222/rakazo").unwrap(),
            "https://github.com/elie222/rakazo"
        );
        assert_eq!(
            normalize_repo_url("https://github.com/elie222/rakazo.git").unwrap(),
            "https://github.com/elie222/rakazo.git"
        );
        assert_eq!(
            normalize_repo_url(" git@github.com:elie222/rakazo.git ").unwrap(),
            "git@github.com:elie222/rakazo.git"
        );
        assert_eq!(
            normalize_repo_url("ssh://git@github.com/elie222/rakazo").unwrap(),
            "ssh://git@github.com/elie222/rakazo"
        );
        // Default ports disappear, hosts lowercase, like `new URL`.
        assert_eq!(
            normalize_repo_url("https://GitHub.COM:443/elie222/rakazo").unwrap(),
            "https://github.com/elie222/rakazo"
        );
    }

    #[test]
    fn repo_url_rejects_smuggled_or_credential_shapes() {
        for bad in [
            "http://github.com/a/b",
            "file:///etc/passwd",
            "https://user:pw@github.com/a/b",
            "https://user@github.com/a/b",
            "--upload-pack=id",
            "https://github.com/a/b?x=1",
            "https://github.com/a/b#frag",
            "https://github.com/onlyowner",
            "https://github.com/a/../b",
            "-https://github.com/a/b",
            "https://git hub.com/a/b",
            "",
        ] {
            assert!(normalize_repo_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn official_identity_matches_both_spellings() {
        assert!(is_official_repo_url("https://github.com/elie222/rakazo"));
        assert!(is_official_repo_url(
            "https://github.com/rakazobot/rakazo.git"
        ));
        assert!(is_official_repo_url("git@github.com:elie222/rakazo"));
        assert!(!is_official_repo_url("https://github.com/example/fork"));
        assert_eq!(
            repo_identity("ssh://git@GitHub.com:22/Elie222/Rakazo.git").as_deref(),
            Some("github.com/elie222/rakazo")
        );
    }

    #[test]
    fn branch_validation_mirrors_git_ref_rules() {
        assert_eq!(normalize_update_branch("main").unwrap(), "main");
        assert_eq!(
            normalize_update_branch("feature/main").unwrap(),
            "feature/main"
        );
        for bad in [
            "--exec=id",
            "",
            "a..b",
            "a@{b}",
            "a b",
            "a~b",
            "a:b",
            "-main",
            "@",
            "main.",
            "/main",
            "main/",
            "a//b",
            ".hidden",
            "x.lock",
            "dir/x.lock",
        ] {
            assert!(normalize_update_branch(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn request_validation_defaults_to_stable_and_detects_official() {
        let request = validate_update_request(&json!({
            "repoUrl": "https://github.com/elie222/rakazo",
            "branch": "main",
        }))
        .unwrap();
        assert!(request.official);
        assert_eq!(request.channel, UpdateChannel::Stable);

        let request = validate_update_request(&json!({
            "repoUrl": "https://github.com/example/fork",
            "branch": "dev",
            "channel": "main",
        }))
        .unwrap();
        assert!(!request.official);
        assert_eq!(request.channel, UpdateChannel::Main);

        assert!(validate_update_request(&json!({})).is_err());
        assert!(
            validate_update_request(&json!({
                "repoUrl": "https://github.com/a/b",
                "branch": "main",
                "channel": "nightly",
            }))
            .is_err()
        );
        assert!(
            validate_update_request(&json!({
                "repoUrl": "https://github.com/a/b",
                "branch": "main",
                "channel": null,
            }))
            .is_err()
        );
    }

    #[test]
    fn porcelain_parsing_and_commit_shape() {
        let status = parse_git_status_porcelain(" M src/a.ts\n?? ignored\n\n");
        assert!(!status.clean);
        assert_eq!(status.changed, vec!["src/a.ts", "ignored"]);
        assert!(parse_git_status_porcelain("").clean);
        assert!(is_git_commit(&"a".repeat(40)));
        assert!(is_git_commit(&format!(" {} ", "b".repeat(64))));
        assert!(!is_git_commit(&"a".repeat(39)));
        assert!(!is_git_commit(&"A".repeat(40)));
    }
}
