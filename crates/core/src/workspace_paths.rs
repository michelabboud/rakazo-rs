//! Workspace path rules every computer tool shares
//! (TOOL-16 step 1). TS source:
//! `computer-support.ts` path functions. A path is
//! always relative to the workspace root once
//! normalized; `..` never leaves it.

/// The virtual home bots see on every computer.
pub const VIRTUAL_HOME: &str = "/home/rakazo";

/// A path that leaves the folder it must stay in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathError(pub &'static str);

impl PathError {
    /// `normalizeWorkspacePath` refusal.
    pub const ESCAPES_WORKSPACE: Self = Self("Path escapes the computer workspace");
    /// `resolveBotUploadPath` refusal.
    pub const ESCAPES_BOT: Self = Self("Path escapes the bot workspace");
}

impl std::fmt::Display for PathError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for PathError {}

/// Backslashes read as slashes and leading slashes
/// drop, so `./notes` and `/notes` both mean `notes`;
/// only `..` can leave, and it is refused.
pub fn normalize(value: &str) -> Result<String, PathError> {
    let normalized = value.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(PathError::ESCAPES_WORKSPACE);
        }
        segments.push(segment);
    }
    Ok(segments.join("/"))
}

/// Node `path.posix.join` for two parts (the tail is
/// already normalized by callers, but `.` and `..`
/// resolve the way Node resolves them).
fn posix_join(root: &str, tail: &str) -> String {
    if root.is_empty() {
        return tail.to_owned();
    }
    if tail.is_empty() {
        return root.to_owned();
    }
    let absolute = root.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in root.split('/').chain(tail.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                if matches!(segments.last(), Some(last) if *last != "..") {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_owned()
        } else {
            format!("/{joined}")
        }
    } else {
        joined
    }
}

/// The path relative to `root` when it already sits
/// under it (a root bots see in their shell keeps
/// only its tail); anything else normalizes as-is.
pub fn workspace_relative(root: &str, value: &str) -> Result<String, PathError> {
    let normalized = normalize(value)?;
    let root_relative = normalize(root)?;
    if root_relative.is_empty() {
        return Ok(normalized);
    }
    if normalized == root_relative {
        return Ok(String::new());
    }
    Ok(normalized
        .strip_prefix(&format!("{root_relative}/"))
        .map(str::to_owned)
        .unwrap_or(normalized))
}

/// `root` joined with the tail of `relative` below it.
pub fn workspace_path(root: &str, relative: &str) -> Result<String, PathError> {
    let tail = workspace_relative(root, relative)?;
    Ok(if tail.is_empty() {
        root.to_owned()
    } else {
        posix_join(root, &tail)
    })
}

/// The directory a command runs in: empty, `.`, `/`,
/// the workspace root and any home alias mean the
/// root; absolute paths under one of them keep their
/// tail; anything else is taken relative to the root.
pub fn workspace_cwd(root: &str, cwd: Option<&str>, homes: &[&str]) -> Result<String, PathError> {
    let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty() && *cwd != "." && *cwd != "/") else {
        return Ok(root.to_owned());
    };
    let mut prefixes: Vec<&str> = vec![root, VIRTUAL_HOME];
    prefixes.extend(homes.iter().copied());
    for prefix in prefixes {
        if cwd == prefix {
            return Ok(root.to_owned());
        }
        if let Some(rest) = cwd
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return workspace_path(root, rest);
        }
    }
    workspace_path(root, cwd)
}

/// A bot's folder on a team computer (`bots/<bot id>`).
pub fn team_bot_workspace_directory(bot_id: &str) -> Result<String, PathError> {
    Ok(posix_join("bots", &normalize(bot_id)?))
}

/// Whether the path names the team root itself:
/// `shared`, `shared/…`, `bots` or `bots/…`.
pub fn is_team_root_path(value: &str) -> bool {
    value == "shared"
        || value.starts_with("shared/")
        || value == "bots"
        || value.starts_with("bots/")
}

/// An absolute path that does not start at the
/// workspace home, such as `/tmp/report.pdf`.
pub fn outside_workspace_home(value: &str) -> bool {
    (value.starts_with('/') || value.starts_with('\\')) && expand_home_prefix(value) == value
}

fn expand_home_prefix(value: &str) -> String {
    if let Some(rest) = value.strip_prefix('~') {
        if rest.is_empty() {
            return "/".to_owned();
        }
        if rest.starts_with('/') || rest.starts_with('\\') {
            return rest.to_owned();
        }
        return value.to_owned();
    }
    // [\/]home[\/]rakazo([\/]|$)
    let bytes = value.as_bytes();
    let home_at = |at: usize| -> Option<usize> {
        // Index just past `rakazo` when the pattern holds at `at`.
        let after_home = at.checked_add(5)?;
        if bytes.get(at + 1..after_home) != Some(b"home")
            || !matches!(bytes.get(after_home), Some(b'/') | Some(b'\\'))
        {
            return None;
        }
        let after = after_home + 7;
        if bytes.get(after_home + 1..after) != Some(b"rakazo") {
            return None;
        }
        Some(after)
    };
    if matches!(bytes.first(), Some(b'/') | Some(b'\\'))
        && let Some(after) = home_at(0)
    {
        return match bytes.get(after) {
            None => "/".to_owned(),
            Some(separator) if *separator == b'/' || *separator == b'\\' => {
                value[after..].to_owned()
            }
            _ => value.to_owned(),
        };
    }
    value.to_owned()
}

/// The path after a leading `/` (the virtual root),
/// or `None` when the path is relative.
pub fn strip_virtual_workspace_root(value: &str) -> Option<String> {
    let portable = value.replace('\\', "/");
    if portable == "/" {
        return Some(String::new());
    }
    portable.strip_prefix('/').map(str::to_owned)
}

/// How a bot's paths sit on its computer: its own
/// folder, or the shared team root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceScope {
    /// A dedicated computer: paths are the bot's own.
    Own,
    /// A team computer: relative paths land under
    /// `bots/<bot id>` unless they name the team root.
    Team {
        /// The bot whose folder relative paths use.
        bot_id: String,
    },
}

impl WorkspaceScope {
    /// From a stored computer scope (`team` shares;
    /// `dedicated` and `member` are the bot's own).
    pub fn from_mode(mode: &str, bot_id: &str) -> Self {
        match mode {
            "team" => Self::Team {
                bot_id: bot_id.to_owned(),
            },
            _ => Self::Own,
        }
    }

    /// Whether this is a shared team computer.
    pub fn is_team(&self) -> bool {
        matches!(self, Self::Team { .. })
    }

    /// The bot's folder on a team computer.
    pub fn team_bot_directory(&self) -> Result<String, PathError> {
        match self {
            Self::Team { bot_id } => team_bot_workspace_directory(bot_id),
            Self::Own => Ok(String::new()),
        }
    }

    /// Where a requested path is stored (TS
    /// `resolveBotWorkspacePath`): a leading `/` (or a
    /// home alias) names the root; on a team computer
    /// anything else sits under the bot's folder
    /// unless it already names the team root.
    pub fn resolve(&self, path: &str) -> Result<String, PathError> {
        let requested = expand_home_prefix(path);
        let Self::Team { bot_id } = self else {
            return Ok(requested);
        };
        let explicit = strip_virtual_workspace_root(&requested);
        let normalized = normalize(explicit.as_deref().unwrap_or(&requested))?;
        if explicit.is_some() || is_team_root_path(&normalized) {
            return Ok(normalized);
        }
        let bot_dir = team_bot_workspace_directory(bot_id)?;
        Ok(posix_join(&bot_dir, &normalized))
    }

    /// What the model sees for a stored path (TS
    /// `displayBotWorkspacePath`): a bot-relative
    /// request on a team computer shows without its
    /// folder prefix; every other path shows stored.
    pub fn display(&self, requested: &str, stored: &str) -> Result<String, PathError> {
        let Self::Team { bot_id } = self else {
            return Ok(stored.to_owned());
        };
        if !is_bot_relative_request(requested)? {
            return Ok(stored.to_owned());
        }
        let normalized = normalize(stored)?;
        let bot_dir = team_bot_workspace_directory(bot_id)?;
        if normalized == bot_dir {
            return Ok(String::new());
        }
        Ok(normalized
            .strip_prefix(&format!("{bot_dir}/"))
            .map(str::to_owned)
            .unwrap_or(normalized))
    }

    /// The directory a requested cwd names (TS
    /// `resolveBotWorkspaceCwd`): on a team computer
    /// the bot's folder by default; elsewhere the
    /// request expanded out of its home alias.
    pub fn resolve_cwd(&self, cwd: Option<&str>) -> Result<Option<String>, PathError> {
        match self {
            Self::Own => {
                let Some(cwd) = cwd else {
                    return Ok(None);
                };
                let expanded = expand_home_prefix(cwd);
                if expanded == cwd {
                    return Ok(Some(cwd.to_owned()));
                }
                Ok(strip_virtual_workspace_root(&expanded).filter(|stripped| !stripped.is_empty()))
            }
            Self::Team { .. } => {
                let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty() && *cwd != ".") else {
                    return Ok(Some(self.team_bot_directory()?));
                };
                if cwd.starts_with('/') || is_windows_absolute(cwd) {
                    return Ok(Some(cwd.to_owned()));
                }
                Ok(Some(self.resolve(cwd)?))
            }
        }
    }

    /// A path a person may write while controlling
    /// this bot (TS `resolveBotUploadPath`): its home,
    /// or `shared/…`; anything else is refused.
    pub fn resolve_upload(&self, path: &str) -> Result<String, PathError> {
        let stored = self.resolve(path)?;
        if !self.is_team() {
            return normalize(&stored);
        }
        let normalized = normalize(&stored)?;
        let bot_dir = self.team_bot_directory()?;
        if normalized == bot_dir
            || normalized.starts_with(&format!("{bot_dir}/"))
            || normalized == "shared"
            || normalized.starts_with("shared/")
        {
            Ok(normalized)
        } else {
            Err(PathError::ESCAPES_BOT)
        }
    }
}

fn is_bot_relative_request(value: &str) -> Result<bool, PathError> {
    if strip_virtual_workspace_root(&expand_home_prefix(value)).is_some() {
        return Ok(false);
    }
    Ok(!is_team_root_path(&normalize(value)?))
}

/// Node `path.win32.isAbsolute`: a drive or UNC path.
fn is_windows_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\'))
        || value.starts_with("//")
        || value.starts_with("\\\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team() -> WorkspaceScope {
        WorkspaceScope::Team {
            bot_id: "b1".to_owned(),
        }
    }

    #[test]
    fn normalize_cases() {
        assert_eq!(normalize("").unwrap(), "");
        assert_eq!(normalize("/").unwrap(), "");
        assert_eq!(normalize("./notes").unwrap(), "notes");
        assert_eq!(normalize("/notes/a.txt").unwrap(), "notes/a.txt");
        assert_eq!(normalize("notes\\a.txt").unwrap(), "notes/a.txt");
        assert_eq!(normalize("a/./b//c").unwrap(), "a/b/c");
        assert_eq!(normalize("../x").unwrap_err(), PathError::ESCAPES_WORKSPACE);
        assert_eq!(
            normalize("a/../../x").unwrap_err(),
            PathError::ESCAPES_WORKSPACE
        );
    }

    #[test]
    fn own_resolve_keeps_expanded_path() {
        let own = WorkspaceScope::Own;
        assert_eq!(own.resolve("notes/a.txt").unwrap(), "notes/a.txt");
        assert_eq!(own.resolve("/notes/a.txt").unwrap(), "/notes/a.txt");
        assert_eq!(own.resolve("~/notes").unwrap(), "/notes");
        assert_eq!(own.resolve("/home/rakazo/notes").unwrap(), "/notes");
        assert_eq!(own.resolve("~").unwrap(), "/");
    }

    #[test]
    fn team_resolve_lands_under_bot_folder() {
        let team = team();
        assert_eq!(team.resolve("notes/a.txt").unwrap(), "bots/b1/notes/a.txt");
        assert_eq!(team.resolve("").unwrap(), "bots/b1");
        assert_eq!(team.resolve(".").unwrap(), "bots/b1");
        assert_eq!(team.resolve("/notes/a.txt").unwrap(), "notes/a.txt");
        assert_eq!(team.resolve("/").unwrap(), "");
        assert_eq!(team.resolve("~/notes").unwrap(), "notes");
        assert_eq!(team.resolve("shared/x.txt").unwrap(), "shared/x.txt");
        assert_eq!(team.resolve("shared").unwrap(), "shared");
        assert_eq!(team.resolve("bots").unwrap(), "bots");
        assert_eq!(team.resolve("bots/b2/secret").unwrap(), "bots/b2/secret");
        assert_eq!(team.resolve("/shared/x").unwrap(), "shared/x");
        assert_eq!(
            team.resolve("../x").unwrap_err(),
            PathError::ESCAPES_WORKSPACE
        );
    }

    #[test]
    fn display_strips_bot_folder_for_relative_requests() {
        let team = team();
        assert_eq!(
            team.display("notes/a.txt", "bots/b1/notes/a.txt").unwrap(),
            "notes/a.txt"
        );
        assert_eq!(team.display("", "bots/b1").unwrap(), "");
        assert_eq!(
            team.display("/notes/a.txt", "notes/a.txt").unwrap(),
            "notes/a.txt"
        );
        assert_eq!(team.display("shared/x", "shared/x").unwrap(), "shared/x");
        assert_eq!(
            team.display("bots/b1/notes", "bots/b1/notes").unwrap(),
            "bots/b1/notes"
        );
        assert_eq!(
            WorkspaceScope::Own.display("notes", "notes").unwrap(),
            "notes"
        );
        assert_eq!(
            team.display("/home/rakazo/bots", "bots/b1").unwrap(),
            "bots/b1"
        );
        assert_eq!(team.display("/", "bots/b1").unwrap(), "bots/b1");
        assert_eq!(
            team.resolve("/home/rakazotest/file.txt").unwrap(),
            "home/rakazotest/file.txt"
        );
        assert_eq!(
            team.resolve("/home/rakazo/../x").unwrap_err(),
            PathError::ESCAPES_WORKSPACE
        );
    }

    #[test]
    fn cwd_rules() {
        let own = WorkspaceScope::Own;
        assert_eq!(own.resolve_cwd(None).unwrap(), None);
        assert_eq!(
            own.resolve_cwd(Some("/tmp/x")).unwrap(),
            Some("/tmp/x".into())
        );
        assert_eq!(
            own.resolve_cwd(Some("~/notes")).unwrap(),
            Some("notes".into())
        );
        assert_eq!(own.resolve_cwd(Some("~")).unwrap(), None);
        let team = team();
        assert_eq!(team.resolve_cwd(None).unwrap(), Some("bots/b1".into()));
        assert_eq!(team.resolve_cwd(Some(".")).unwrap(), Some("bots/b1".into()));
        assert_eq!(
            team.resolve_cwd(Some("notes")).unwrap(),
            Some("bots/b1/notes".into())
        );
        assert_eq!(team.resolve_cwd(Some("/abs")).unwrap(), Some("/abs".into()));
        assert_eq!(
            team.resolve_cwd(Some("C:\\work")).unwrap(),
            Some("C:\\work".into())
        );
    }

    #[test]
    fn upload_scope_rules() {
        let team = team();
        assert_eq!(team.resolve_upload("a.txt").unwrap(), "bots/b1/a.txt");
        assert_eq!(team.resolve_upload("shared/a.txt").unwrap(), "shared/a.txt");
        assert_eq!(
            team.resolve_upload("/shared/a.txt").unwrap(),
            "shared/a.txt"
        );
        assert_eq!(
            team.resolve_upload("/bots/b2/a.txt").unwrap_err(),
            PathError::ESCAPES_BOT
        );
        assert_eq!(
            team.resolve_upload("bots/b2/a.txt").unwrap_err(),
            PathError::ESCAPES_BOT
        );
        assert_eq!(
            WorkspaceScope::Own.resolve_upload("/a.txt").unwrap(),
            "a.txt"
        );
    }

    #[test]
    fn relative_and_home_cases() {
        assert_eq!(
            workspace_relative("/home/rakazo", "/home/rakazo/notes/x").unwrap(),
            "notes/x"
        );
        assert_eq!(
            workspace_relative("/home/rakazo", "/home/rakazo").unwrap(),
            ""
        );
        assert_eq!(workspace_relative("", "notes/x").unwrap(), "notes/x");
        assert_eq!(
            workspace_path("/home/rakazo", "/home/rakazo/notes").unwrap(),
            "/home/rakazo/notes"
        );
        assert_eq!(workspace_path("bots/b1", "notes").unwrap(), "bots/b1/notes");
        assert_eq!(
            workspace_cwd("/home/rakazo", Some("/home/rakazo/notes"), &[]).unwrap(),
            "/home/rakazo/notes"
        );
        assert_eq!(workspace_cwd("/ws", None, &[]).unwrap(), "/ws");
        assert_eq!(workspace_cwd("/ws", Some("/"), &[]).unwrap(), "/ws");
        assert_eq!(
            workspace_cwd("/ws", Some("/custom/notes"), &["/custom"]).unwrap(),
            "/ws/notes"
        );
        assert!(outside_workspace_home("/tmp/report.pdf"));
        assert!(outside_workspace_home("\\tmp\\x"));
        assert!(!outside_workspace_home("/home/rakazo/x"));
        assert!(!outside_workspace_home("~/x"));
        assert!(!outside_workspace_home("notes/x"));
    }
}
