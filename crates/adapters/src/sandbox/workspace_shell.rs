//! Workspace paths, the `find -printf` listing format, and the
//! save exclusions (TS: `computers/sandbox/workspace-shell.ts`,
//! `computers/screens/computer-support.ts` path helpers,
//! `storage/workspace-save-policy.ts` rules). The save rules decide
//! what an export leaves out and what an import skips.

use crate::computers::SandboxError;

/// The published computer image's user home, which is also the
/// portable workspace (TS `COMPUTER_IMAGE_WORKSPACE`).
pub const WORKSPACE: &str = "/home/rakazo";

/// The `find -printf` format every listing uses: the path below the
/// starting point, type, size and octal mode, each NUL-terminated so
/// any file name survives.
pub const FIND_ENTRY_FORMAT: &str = "%P\\0%y\\0%s\\0%m\\0";

/// An entry `find` reports as vanished mid-walk; the rest of the
/// walk is intact.
pub const VANISHED_ENTRY_ERROR: &str = "No such file or directory";

/// tar reports these for a file that vanished or changed while it
/// was archived. A file that shrank ("padding with zeros") is left
/// out: its archived bytes are not the file's.
pub const ARCHIVE_TOLERATED_ERRORS: [&str; 4] = [
    VANISHED_ENTRY_ERROR,
    "File removed before we read it",
    "file changed as we read it",
    "Exiting with failure status due to previous errors",
];

/// Quote one shell word (TS `shellQuote` from desktop-runtime).
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// `grep` arguments matching a line that ends with any of `errors`.
pub fn grep_line_endings(errors: &[&str]) -> String {
    errors
        .iter()
        .map(|error| format!("-e {}", shell_quote(&format!("{error}$"))))
        .collect::<Vec<_>>()
        .join(" ")
}

/// TS `normalizeWorkspacePath`: `\` becomes `/`, leading slashes
/// drop, empty and `.` segments drop, and any `..` segment refuses
/// (only `..` can leave the workspace).
pub fn normalize_workspace_path(value: &str) -> Result<String, SandboxError> {
    let normalized = value.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let mut segments = Vec::new();
    for segment in normalized.split('/') {
        if segment == ".." {
            return Err(SandboxError::WorkspacePath);
        }
        if !segment.is_empty() && segment != "." {
            segments.push(segment);
        }
    }
    Ok(segments.join("/"))
}

/// A path already under `root` keeps only its tail, so the root is
/// not nested inside itself.
pub fn workspace_relative_path(root: &str, value: &str) -> Result<String, SandboxError> {
    let normalized = normalize_workspace_path(value)?;
    let root_relative = normalize_workspace_path(root)?;
    if root_relative.is_empty() {
        return Ok(normalized);
    }
    if normalized == root_relative {
        return Ok(String::new());
    }
    match normalized.strip_prefix(&format!("{root_relative}/")) {
        Some(tail) => Ok(tail.to_owned()),
        None => Ok(normalized),
    }
}

/// The absolute workspace path for `relative` under `root`.
pub fn workspace_path(root: &str, relative: &str) -> Result<String, SandboxError> {
    let tail = workspace_relative_path(root, relative)?;
    if tail.is_empty() {
        return Ok(root.to_owned());
    }
    if let Some(stripped) = root.strip_suffix('/') {
        Ok(format!("{stripped}/{tail}"))
    } else {
        Ok(format!("{root}/{tail}"))
    }
}

/// The directory a command runs in. Empty, `.`, `/`, the workspace
/// root and any home alias mean the root; absolute paths under one
/// of them keep their tail; anything else is taken relative to the
/// root. `..` segments refuse, so a cwd cannot leave the workspace.
pub fn workspace_cwd(
    root: &str,
    cwd: Option<&str>,
    homes: &[&str],
) -> Result<String, SandboxError> {
    let Some(cwd) = cwd else {
        return Ok(root.to_owned());
    };
    if cwd.is_empty() || cwd == "." || cwd == "/" {
        return Ok(root.to_owned());
    }
    for prefix in std::iter::once(root)
        .chain(std::iter::once(WORKSPACE))
        .chain(homes.iter().copied())
    {
        if cwd == prefix {
            return Ok(root.to_owned());
        }
        if let Some(tail) = cwd.strip_prefix(&format!("{prefix}/")) {
            return workspace_path(root, tail);
        }
    }
    workspace_path(root, cwd)
}

/// One entry of a `find -printf` listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundEntry {
    pub path: String,
    /// `find`'s `%y`: `f` file, `d` directory, `l` link and so on.
    pub kind: char,
    pub size: u64,
    pub mode: u32,
}

fn malformed() -> SandboxError {
    SandboxError::Other("malformed file listing".to_owned())
}

/// Reads the output of `find -printf FIND_ENTRY_FORMAT`.
pub fn parse_find_entries(output: &str) -> Result<Vec<FoundEntry>, SandboxError> {
    let mut fields: Vec<&str> = output.split('\0').collect();
    if fields.pop() != Some("") || !fields.len().is_multiple_of(4) {
        return Err(malformed());
    }
    let mut entries = Vec::new();
    for record in fields.chunks(4) {
        let (path, kind, size, mode) = (record[0], record[1], record[2], record[3]);
        let bytes: u64 = if !size.is_empty() && size.bytes().all(|b| b.is_ascii_digit()) {
            size.parse().map_err(|_| malformed())?
        } else {
            return Err(malformed());
        };
        if path.is_empty()
            || kind.len() != 1
            || !"bcdpflsD".contains(kind)
            || mode.is_empty()
            || mode.len() > 4
            || !mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
        {
            return Err(malformed());
        }
        entries.push(FoundEntry {
            path: path.to_owned(),
            kind: kind.chars().next().unwrap(),
            size: bytes,
            mode: u32::from_str_radix(mode, 8).map_err(|_| malformed())?,
        });
    }
    Ok(entries)
}

// --- The save exclusions (TS `workspace-save-policy.ts`) ---

const CACHE_DIRECTORY_TAG: &str = "CACHEDIR.TAG";
const CACHE_DIRECTORY_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
const MAX_PRUNED_CACHE_DIRECTORIES: u32 = 1000;
const MAX_CACHE_DIRECTORY_TAG_BYTES: u32 = 1024;

const BROWSER_DIRECTORIES: [&str; 30] = [
    "Cache",
    "Code Cache",
    "CacheStorage",
    "GPUCache",
    "GrShaderCache",
    "ShaderCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GraphiteDawnCache",
    "Crashpad",
    "startup_cache",
    "cache2",
    "ActorSafetyLists",
    "CertificateRevocation",
    "component_crx_cache",
    "Crowd Deny",
    "DeferredBrowserMetrics",
    "Dictionaries",
    "extensions_crx_cache",
    "hyphen-data",
    "OnDeviceHeadSuggestModel",
    "OptimizationHints",
    "PKIMetadata",
    "Safe Browsing",
    "SafetyTips",
    "screen_ai",
    "Subresource Filter",
    "WasmTtsEngine",
    "WidevineCdm",
    "ZxcvbnData",
];

const BROWSER_FILES: [&str; 8] = [
    "BrowserMetrics",
    "BrowserMetrics-spare.pma",
    "DevToolsActivePort",
    "SingletonCookie",
    "SingletonLock",
    "SingletonSocket",
    ".parentlock",
    "lock",
];

fn escape_regex_names(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| {
            let mut escaped = String::new();
            for ch in name.chars() {
                if ".*+?^${}()|[]\\".contains(ch) {
                    escaped.push('\\');
                }
                escaped.push(ch);
            }
            escaped
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExclusionKind {
    Directory,
    File,
    Entry,
    Any,
}

struct Exclusion {
    pattern: String,
    kind: ExclusionKind,
    names: &'static [&'static str],
}

const CACHE_DIRECTORIES: [&str; 11] = [
    ".cache",
    ".npm",
    ".pnpm-store",
    ".local/share/pnpm/store",
    "node_modules",
    ".venv",
    "__pycache__",
    ".next",
    ".turbo",
    ".yarn/cache",
    "go/pkg/mod",
];

fn exclusions() -> Vec<Exclusion> {
    vec![
        Exclusion {
            pattern: "(.*/)?(\\.cache|\\.npm|\\.pnpm-store|\\.local/share/pnpm/store|node_modules|\\.venv|__pycache__|\\.next|\\.turbo|\\.yarn/cache)".to_owned(),
            kind: ExclusionKind::Directory,
            names: &CACHE_DIRECTORIES[..10],
        },
        Exclusion {
            pattern: "go/pkg/mod".to_owned(),
            kind: ExclusionKind::Directory,
            names: &CACHE_DIRECTORIES[10..],
        },
        Exclusion {
            pattern: "(.*/)?([^/]*\\.log|core|core\\.[0-9]+)".to_owned(),
            kind: ExclusionKind::File,
            names: &[],
        },
        Exclusion {
            pattern: format!(
                "\\.browser-profiles/(.*/)?({})",
                escape_regex_names(&BROWSER_DIRECTORIES)
            ),
            kind: ExclusionKind::Any,
            names: &BROWSER_DIRECTORIES,
        },
        Exclusion {
            pattern: format!(
                "\\.browser-profiles/(.*/)?({})",
                escape_regex_names(&BROWSER_FILES)
            ),
            kind: ExclusionKind::Entry,
            names: &BROWSER_FILES,
        },
    ]
}

/// Whether `joined` (a path prefix) matches one exclusion rule. The
/// TS rules are anchored regexes; these matchers are their exact
/// string equivalents for the patterns above.
fn exclusion_matches(rule: &Exclusion, joined: &str) -> bool {
    match rule.kind {
        ExclusionKind::Directory
            if !rule.names.is_empty() && rule.pattern.starts_with("(.*/)?(") =>
        {
            rule.names
                .iter()
                .any(|alt| joined == *alt || joined.ends_with(&format!("/{alt}")))
        }
        ExclusionKind::Directory => joined == "go/pkg/mod",
        ExclusionKind::File => {
            let last = joined.rsplit('/').next().unwrap_or(joined);
            last.ends_with(".log")
                || last == "core"
                || last
                    .strip_prefix("core.")
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        }
        ExclusionKind::Any | ExclusionKind::Entry => {
            let Some(rest) = joined.strip_prefix(".browser-profiles/") else {
                return false;
            };
            rule.names
                .iter()
                .any(|name| rest == *name || rest.ends_with(&format!("/{name}")))
        }
    }
}

/// Paths are relative to the home; file patterns never exclude
/// directories.
pub fn should_skip_portable_workspace_file(relative: &str, is_directory: bool) -> bool {
    let trimmed = relative.strip_prefix("./").unwrap_or(relative);
    let segments: Vec<&str> = trimmed.split('/').collect();
    let last_index = segments.len() - 1;
    exclusions().iter().any(|rule| {
        (0..segments.len()).any(|index| {
            let last = index == last_index;
            match rule.kind {
                ExclusionKind::File if !last || is_directory => return false,
                ExclusionKind::Directory if last && !is_directory => return false,
                ExclusionKind::Entry if !last => return false,
                _ => {}
            }
            let joined = segments[..=index].join("/");
            exclusion_matches(rule, &joined)
        })
    })
}

/// A shell command run from the home that walks the files a save
/// keeps; append find actions such as `-printf '%P\0'`. Excluded
/// directories are never descended into.
pub fn workspace_save_find_command() -> String {
    let excluded = exclusions()
        .iter()
        .map(|rule| {
            let kind_prefix = match rule.kind {
                ExclusionKind::Directory => "-type d ",
                ExclusionKind::File => "-type f ",
                ExclusionKind::Entry | ExclusionKind::Any => "",
            };
            format!(
                "\\( {kind_prefix}-regex {} \\)",
                shell_quote(&format!("./{}", rule.pattern))
            )
        })
        .collect::<Vec<_>>()
        .join(" -o ");
    let find = "find . -regextype posix-extended";
    let script = [
        "export LC_ALL=C".to_owned(),
        format!(
            "tags=$({find} \\( {excluded} \\) -prune -o -name {CACHE_DIRECTORY_TAG} -type f -size -{MAX_CACHE_DIRECTORY_TAG_BYTES}c ! -path ./{CACHE_DIRECTORY_TAG} ! -path '*\\n*' -exec awk {} {{}} + 2>/dev/null | head -n {MAX_PRUNED_CACHE_DIRECTORIES} | sed -e 's|/{}$||' -e 's/[][*?\\\\]/\\\\&/g' -e 'i\\\n-o\\\n-path')",
            shell_quote(&format!(
                "FNR == 1 && index($0, \"{CACHE_DIRECTORY_SIGNATURE}\") == 1 {{ print FILENAME }} {{ nextfile }}"
            )),
            CACHE_DIRECTORY_TAG.replace('.', "\\."),
        ),
        "IFS='\\n'".to_owned(),
        "set -f".to_owned(),
        "set -- $tags \\) \\) -prune -o -type f \"$@\"".to_owned(),
        format!("exec {find} \\( {excluded} -o -type d \\( -false \"$@\""),
    ]
    .join("\n");
    format!("sh -c {} workspace-save", shell_quote(&script))
}
