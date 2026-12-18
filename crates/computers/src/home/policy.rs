//! The workspace save policy (TS
//! `workspace-save-policy.ts`): what a save leaves out,
//! the cache-directory tag, the save limits, and the
//! `find` command a remote computer runs to walk a home.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use super::HomeError;
use super::paths::open_read_no_follow;

const GIB: u64 = 1024 * 1024 * 1024;
/// Saved homes are read back within the archive limits,
/// so a save cannot exceed this many GiB.
const MAX_SAVE_GIB: f64 = 100.0;

/// Bounds a save may copy (TS `WorkspaceExportLimits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceExportLimits {
    pub max_bytes: u64,
    pub max_files: u64,
}

/// The default most one save copies; a larger home keeps
/// running unsaved.
pub const WORKSPACE_SAVE_LIMITS: WorkspaceExportLimits = WorkspaceExportLimits {
    max_bytes: 5 * GIB,
    max_files: 1_000_000,
};

pub(crate) fn invalid_limit() -> HomeError {
    HomeError::InvalidLimit(format!(
        "WORKSPACE_SAVE_MAX_GB must be a number of GiB between 0 and {MAX_SAVE_GIB}, such as 5 or 20"
    ))
}

/// The save limits for one `WORKSPACE_SAVE_MAX_GB` value
/// (TS `workspaceSaveLimits`): GiB, decimals allowed, up
/// to 100; unset or blank keeps the default.
pub fn workspace_save_limits_from_value(
    value: Option<&str>,
) -> Result<WorkspaceExportLimits, HomeError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(WORKSPACE_SAVE_LIMITS);
    };
    let valid_shape = {
        let (whole, frac_ok) = match value.split_once('.') {
            Some((whole, frac)) => (whole, !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit())),
            None => (value, true),
        };
        !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && frac_ok
    };
    if !valid_shape {
        return Err(invalid_limit());
    }
    let gib: f64 = value.parse().map_err(|_| invalid_limit())?;
    let max_bytes = (gib * GIB as f64).floor();
    if max_bytes < 1.0 || gib > MAX_SAVE_GIB {
        return Err(invalid_limit());
    }
    Ok(WorkspaceExportLimits {
        max_bytes: max_bytes as u64,
        ..WORKSPACE_SAVE_LIMITS
    })
}

/// The deployment's save limits from the environment.
pub fn workspace_save_limits() -> Result<WorkspaceExportLimits, HomeError> {
    workspace_save_limits_from_value(
        std::env::var("WORKSPACE_SAVE_MAX_GB").ok().as_deref(),
    )
}

/// How an exclusion pattern applies (TS `kind`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Directory,
    File,
    Any,
    Entry,
}

struct Rule {
    kind: RuleKind,
    regex: regex::Regex,
}

const BROWSER_DIRECTORIES: &[&str] = &[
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
    // Components and models the browser downloads again on its own; each copy is per bot.
    "ActorSafetyLists",
    "CertificateRevocation",
    "component_crx_cache",
    "Crowd Deny",
    "DeferredBrowserMetrics",
    "Dictionaries",
    "extensions_crx_cache",
    "hyphen-data",
    "OnDeviceHeadSuggestModel",
    "optimization_guide_model_store",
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

const BROWSER_FILES: &[&str] = &[
    "BrowserMetrics",
    "BrowserMetrics-spare.pma",
    "DevToolsActivePort",
    "SingletonCookie",
    "SingletonLock",
    "SingletonSocket",
    ".parentlock",
    "lock",
];

fn alternatives(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| {
            let mut escaped = String::with_capacity(name.len());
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

/// The exclusion patterns in TS order. POSIX extended
/// expressions also run in GNU find; keep the policy
/// here, including the browser's historical matching.
fn exclusion_rules() -> Vec<(String, RuleKind)> {
    vec![
        (
            r"(.*/)?(\.cache|\.npm|\.pnpm-store|\.local/share/pnpm/store|node_modules|\.venv|__pycache__|\.next|\.turbo|\.yarn/cache)"
                .to_owned(),
            RuleKind::Directory,
        ),
        ("go/pkg/mod".to_owned(), RuleKind::Directory),
        (
            r"(.*/)?([^/]*\.log|core|core\.[0-9]+)".to_owned(),
            RuleKind::File,
        ),
        (
            format!(
                r"\.browser-profiles/(.*/)?({})",
                alternatives(BROWSER_DIRECTORIES)
            ),
            RuleKind::Any,
        ),
        (
            format!(
                r"\.browser-profiles/(.*/)?({})",
                alternatives(BROWSER_FILES)
            ),
            RuleKind::Entry,
        ),
    ]
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        exclusion_rules()
            .into_iter()
            .map(|(pattern, kind)| Rule {
                regex: regex::Regex::new(&format!("^{pattern}$"))
                    .expect("save-policy patterns are valid regexes"),
                kind,
            })
            .collect()
    })
}

/// Paths are relative to the home; file patterns never
/// exclude directories (TS `shouldSkipPortableWorkspaceFile`).
pub fn should_skip_portable_workspace_file(relative: &str, is_directory: bool) -> bool {
    let relative = relative.strip_prefix("./").unwrap_or(relative);
    let segments: Vec<&str> = relative.split('/').collect();
    rules().iter().any(|rule| {
        segments.iter().enumerate().any(|(index, _)| {
            let last = index == segments.len() - 1;
            if rule.kind == RuleKind::File && (!last || is_directory) {
                return false;
            }
            if rule.kind == RuleKind::Directory && last && !is_directory {
                return false;
            }
            if rule.kind == RuleKind::Entry && !last {
                return false;
            }
            rule.regex.is_match(&segments[..=index].join("/"))
        })
    })
}

/// True when any parent directory segment of `key` is in
/// `dirs` (O(depth) lookup).
pub fn is_inside_directory_set(key: &str, dirs: &HashSet<String>) -> bool {
    if dirs.is_empty() {
        return false;
    }
    let mut slash = key.find('/');
    while let Some(at) = slash {
        if dirs.contains(&key[..at]) {
            return true;
        }
        slash = key[at + 1..].find('/').map(|next| at + 1 + next);
    }
    false
}

/// Cache Directory Tagging (bford.info/cachedir): build
/// tools mark rebuildable output this way.
pub const CACHE_DIRECTORY_TAG: &str = "CACHEDIR.TAG";
pub const CACHE_DIRECTORY_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
const MAX_PRUNED_CACHE_DIRECTORIES: usize = 1000;
/// Real tags are a few lines; a larger file is not one,
/// and the shell check never reads it.
pub const MAX_CACHE_DIRECTORY_TAG_BYTES: u64 = 1024;

/// True when `directory` holds a cache directory tag; a
/// save leaves the whole directory out.
pub fn is_tagged_cache_directory(directory: &Path) -> bool {
    // Like find's -type f: a symlinked tag is not followed
    // and a pipe named like one cannot block.
    let tag = directory.join(CACHE_DIRECTORY_TAG);
    let Ok(info) = std::fs::symlink_metadata(&tag) else {
        return false;
    };
    if !info.file_type().is_file() || info.len() >= MAX_CACHE_DIRECTORY_TAG_BYTES {
        return false;
    }
    let Ok(mut handle) = open_read_no_follow(&tag, true) else {
        return false;
    };
    let expected = CACHE_DIRECTORY_SIGNATURE.as_bytes();
    let mut buffer = vec![0u8; expected.len()];
    match handle.read_exact(&mut buffer) {
        Ok(()) => buffer == expected,
        Err(_) => false,
    }
}

/// `'value'` with embedded quotes escaped (TS `shellQuote`).
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// A shell command run from the home that walks the files
/// a save keeps; append find actions such as
/// `-printf '%P\0'`. Excluded directories are never
/// descended into. Tagged cache directories are found by
/// a first walk, since one find cannot prune on a file
/// inside the directory without starting a process per
/// directory; the second walk reads the directory
/// entries the first cached.
pub fn workspace_save_find_command() -> String {
    let excluded = exclusion_rules()
        .iter()
        .map(|(pattern, kind)| {
            let ty = match kind {
                RuleKind::Directory => "-type d ",
                RuleKind::File => "-type f ",
                _ => "",
            };
            format!(r"\( {ty}-regex {} \)", shell_quote(&format!("./{pattern}")))
        })
        .collect::<Vec<_>>()
        .join(" -o ");
    let find = "find . -regextype posix-extended";
    let script = [
        // Byte-wise C locale keeps every ASCII pattern and fnmatch -path
        // check fast without per-path multibyte decoding, while
        // preserving raw UTF-8 path bytes.
        "export LC_ALL=C".to_owned(),
        // Errors only cost a missed tag, which saves that directory;
        // the second walk reports them. Like is_tagged_cache_directory,
        // only a tag that starts with the signature counts.
        format!(
            "tags=$({find} \\( {excluded} \\) -prune -o -name {CACHE_DIRECTORY_TAG} -type f -size -{MAX_CACHE_DIRECTORY_TAG_BYTES}c ! -path ./{CACHE_DIRECTORY_TAG} ! -path '*\n*' -exec awk {} {{}} + 2>/dev/null | head -n {MAX_PRUNED_CACHE_DIRECTORIES} | sed -e 's|/{}$||' -e 's/[][*?\\\\]/\\\\&/g' -e 'i\\\n-o\\\n-path')",
            shell_quote(&format!(
                "FNR == 1 && index($0, \"{CACHE_DIRECTORY_SIGNATURE}\") == 1 {{ print FILENAME }} {{ nextfile }}"
            )),
            CACHE_DIRECTORY_TAG.replace('.', "\\."),
        ),
        "IFS='\n'".to_owned(),
        "set -f".to_owned(),
        // Place the pruned directories and filter before the caller's
        // actions in one O(N) pass.
        "set -- $tags \\) \\) -prune -o -type f \"$@\"".to_owned(),
        format!("exec {find} \\( {excluded} -o -type d \\( -false \"$@\""),
    ]
    .join("\n");
    format!("sh -c {} workspace-save", shell_quote(&script))
}
