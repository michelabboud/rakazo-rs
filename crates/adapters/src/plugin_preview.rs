//! Portable plugin parsing plus a bounded, public-GitHub acquisition
//! adapter. Ported from `packages/adapters/src/integrations/plugin-source.ts`,
//! `plugin-skill-resources.ts`, and `plugin-connectors.ts` in the TypeScript
//! original. No repository code is executed and no files are written.
//!
//! Deviations from the TypeScript original, kept bounded and deliberate:
//! - SKILL.md frontmatter is parsed with a top-level-scalar YAML subset
//!   (plain/quoted scalars and block scalars) rather than full YAML with
//!   legacy repair passes. Nested values read as empty, which only affects
//!   `name`/`description` extraction for well-formed skill files.
//! - Downloads run sequentially instead of with bounded concurrency; the
//!   resulting file set and limits are identical.
//! - Per-request read timeouts replace the single overall deadline signal.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use sha1::{Digest, Sha1};
use sha2::Sha256;

pub const MAX_FILES: usize = 350;
pub const MAX_CATALOG_FILES: usize = 4000;
pub const MAX_CATALOG_SKILLS: usize = 500;
pub const MAX_TREE_ENTRIES: usize = 5000;
pub const MAX_BYTES: usize = 8_000_000;
pub const MAX_CATALOG_BYTES: usize = 30_000_000;
pub const MAX_FILE_BYTES: usize = 100_000;
pub const MAX_SKILL_RESOURCE_BYTES: usize = 512_000;
pub const MAX_AGENT_SKILL_FILES: usize = 300;
pub const MAX_AGENT_SKILL_FILES_BYTES: usize = 8_000_000;
pub const MAX_SKILL_FILES_BYTES: usize = 400_000;

const FULL_SHA_LEN: usize = 40;
const OVERSIZED_FILE: &str = "\u{0}";
const UNREADABLE_FILE: &str = "\u{1}";
const UNFETCHED_FILE: &str = "\u{2}";
const PREVIEW_COMPANION_FILE: &str = "\u{3}";

const SCHEMAS: [&str; 2] = [
    "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
    "https://agent-plugins.org/schemas/1.1.0/plugin.schema.json",
];
/// Legacy manifests by the app that defines them; the first one a plugin has
/// is the one read.
pub const LEGACY_MANIFESTS: [(&str, &str); 4] = [
    (".cursor-plugin/plugin.json", "cursor"),
    (".grok-plugin/plugin.json", "grok"),
    (".claude-plugin/plugin.json", "claude"),
    (".codex-plugin/plugin.json", "codex"),
];
pub const MANIFESTS: [&str; 5] = [
    "plugin.json",
    ".cursor-plugin/plugin.json",
    ".grok-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
];
const UNSUPPORTED_DIRS: [&str; 3] = ["rules", "hooks", "automations"];
const CATALOG_VENDOR_DOMAINS: [&str; 4] = ["cursor.com", "cursor.sh", "grok.com", "x.ai"];

fn is_full_sha(value: &str) -> bool {
    value.len() == FULL_SHA_LEN && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSourceRef {
    pub git_url: String,
    pub ref_: Option<String>,
    pub subdir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginRepoFile {
    pub path: String,
    pub content: String,
    pub blob_sha: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSkillEntry {
    pub name: String,
    pub description: String,
    pub content: String,
    /// Text files beside SKILL.md, keyed by their path relative to the skill folder.
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpTransport {
    StreamableHttp,
    Sse,
}

impl McpTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            McpTransport::StreamableHttp => "streamable_http",
            McpTransport::Sse => "sse",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMcpServerEntry {
    pub name: String,
    pub transport: McpTransport,
    pub endpoint: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkippedKind {
    McpStdio,
    McpInvalid,
    SkillInvalid,
    EditorOnly,
    UnsupportedTransport,
    UnsupportedField,
}

impl SkippedKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkippedKind::McpStdio => "mcp_stdio",
            SkippedKind::McpInvalid => "mcp_invalid",
            SkippedKind::SkillInvalid => "skill_invalid",
            SkippedKind::EditorOnly => "editor_only",
            SkippedKind::UnsupportedTransport => "unsupported_transport",
            SkippedKind::UnsupportedField => "unsupported_field",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSkippedEntry {
    pub kind: SkippedKind,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPlugin {
    pub format: String,
    pub name: String,
    pub version: Option<String>,
    pub description: String,
    pub author: Option<String>,
    pub homepage: Option<String>,
    pub repository: Option<String>,
    pub license: Option<String>,
    pub keywords: Vec<String>,
    pub resolved_sha: String,
    pub digest: String,
    pub legacy_digest: Option<String>,
    pub skills: Vec<PluginSkillEntry>,
    pub mcp_servers: Vec<PluginMcpServerEntry>,
    pub skipped: Vec<PluginSkippedEntry>,
    pub builtin_names: Vec<String>,
}

/// Names of the built-in skills every user already has (the TypeScript
/// `BUILTIN_AGENT_SKILLS` in `builtin-skills.prompt.ts`).
pub const BUILTIN_SKILL_NAMES: [&str; 2] = ["Grill Me", "Rakazo"];

fn has_control_characters(value: &str) -> bool {
    value.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
}

/// Plugin paths must stay inside the plugin directory.
pub fn safe_path(path: &str) -> Result<String, String> {
    let invalid = path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('%')
        || path.contains('#')
        || path.contains('?')
        || path.split('/').any(|p| p.is_empty() || p == "." || p == "..")
        || has_control_characters(path);
    if invalid {
        return Err("Plugin paths must stay inside the plugin directory".to_string());
    }
    Ok(path.to_string())
}

/// URL syntax: https://host/owner/repo[.git][@ref][#subdir]. GitHub's
/// /tree/ref/subdir form is accepted for single-segment refs.
pub fn parse_plugin_source(source: &str) -> Result<PluginSourceRef, String> {
    let input = source.trim();
    if input.is_empty() || input.chars().count() > 2048 {
        return Err("Plugin source must be an HTTPS git URL".to_string());
    }
    let url = reqwest::Url::parse(input)
        .map_err(|_| "Plugin source must be an HTTPS git URL".to_string())?;
    if url.scheme() != "https" {
        return Err("Plugin source must use HTTPS".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Plugin source must not contain credentials".to_string());
    }
    if url.query().is_some() || url.port().is_some() {
        return Err("Plugin source must not contain a query or custom port".to_string());
    }
    let mut subdir = url.fragment().filter(|f| !f.is_empty()).map(str::to_string);
    let mut path = url.path().trim_end_matches('/').to_string();
    let mut ref_: Option<String> = None;
    if let Some(at) = path.find('@') {
        ref_ = Some(path[at + 1..].to_string());
        path.truncate(at);
    }
    let host = url.host_str().unwrap_or_default();
    if host.eq_ignore_ascii_case("github.com") {
        let parts: Vec<String> = path.split('/').map(str::to_string).collect();
        // /owner/repo/tree/ref[/subdir...]
        if parts.len() >= 5 && parts[3] == "tree" && !parts[1].is_empty() && !parts[2].is_empty() {
            path = format!("/{}/{}", parts[1], parts[2]);
            if ref_.is_none() {
                ref_ = Some(parts[4].clone());
            }
            if subdir.is_none() && parts.len() > 5 {
                subdir = Some(parts[5..].join("/"));
            }
        }
    }
    let path = path.strip_suffix(".git").unwrap_or(&path).to_string();
    let segments: Vec<&str> = path.split('/').collect();
    let valid_path = segments.len() == 3
        && segments[0].is_empty()
        && !segments[1].is_empty()
        && !segments[2].is_empty()
        && segments[1].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && segments[2].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && segments[1] != "."
        && segments[2] != "."
        && segments[1] != ".."
        && segments[2] != "..";
    if !valid_path {
        return Err("Plugin source must identify an owner and repository".to_string());
    }
    if let Some(r) = &ref_ {
        let invalid = r.is_empty()
            || r.chars().count() > 200
            || r.contains("..")
            || r.chars().any(|c| matches!(c, '%' | '#' | '?' | '\\') || c.is_whitespace())
            || has_control_characters(r);
        if invalid {
            return Err("Plugin ref is invalid".to_string());
        }
    }
    if let Some(s) = &subdir {
        safe_path(s)?;
    }
    let final_path = if host.eq_ignore_ascii_case("github.com") {
        path.to_lowercase()
    } else {
        path
    };
    Ok(PluginSourceRef {
        git_url: format!("https://{}{}", host, final_path),
        ref_,
        subdir,
    })
}

/// Fetched component files; other paths are only listed (the TypeScript
/// `fileByteLimit`/`isFetchedComponent` rules).
fn is_agent_file(path: &str) -> Option<String> {
    let rest = path.strip_prefix("agents/")?;
    let name = rest.strip_suffix(".md")?;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(name.to_string())
}

fn is_command_file(path: &str) -> Option<String> {
    let rest = path.strip_prefix("commands/")?;
    let name = rest.strip_suffix(".md")?;
    if name.is_empty() || name.contains('/') || name.starts_with('_') {
        return None;
    }
    Some(name.to_string())
}

fn is_skill_document_path(path: &str) -> bool {
    if path == "SKILL.md" {
        return true;
    }
    let skill = |p: &str| {
        p.strip_suffix("/SKILL.md")
            .is_some_and(|d| !d.is_empty() && !d.contains('/'))
    };
    skill(path)
        || path
            .strip_prefix("skills/")
            .is_some_and(skill)
        || path
            .strip_prefix(".agents/skills/")
            .is_some_and(skill)
}

fn skill_folder(path: &str) -> String {
    if path == "SKILL.md" {
        String::new()
    } else {
        path.strip_suffix("SKILL.md").unwrap_or(path).to_string()
    }
}

fn is_within_skill_folder(path: &str, folder: &str) -> bool {
    if folder.is_empty() {
        path != "SKILL.md"
    } else {
        path.starts_with(folder)
    }
}

fn owned_by_skill(path: &str, document: &str, documents: &HashSet<String>) -> bool {
    let folder = skill_folder(document);
    if path == document || !is_within_skill_folder(path, &folder) {
        return false;
    }
    // A nested skill document between the folder and this path owns it instead.
    let mut slash = path.rfind('/');
    while let Some(s) = slash {
        if s < folder.len() {
            break;
        }
        if documents.contains(&format!("{}SKILL.md", &path[..s + 1])) {
            return false;
        }
        slash = path[..s].rfind('/');
    }
    true
}

const AGENT_SKILL_TEXT_EXTENSIONS: &[&str] = &[
    "md", "mdx", "txt", "json", "jsonc", "json5", "jsonl", "yaml", "yml", "csv", "tsv", "toml",
    "ini", "cfg", "conf", "xml", "html", "css", "scss", "py", "sh", "bash", "zsh", "js", "mjs",
    "cjs", "jsx", "ts", "mts", "cts", "tsx", "rb", "go", "rs", "php", "pl", "lua", "ps1", "bat",
    "cmd", "sql", "r", "m", "swift", "java", "kt", "scala", "c", "h", "cpp", "hpp", "cs", "ipynb",
    "sv", "v", "vhd", "vhdl", "xdc", "tcl", "overlay", "service", "timer", "tmpl", "example",
    "lock", "dockerfile",
];
const AGENT_SKILL_TEXT_FILENAMES: [&str; 9] = [
    "authors", "changelog", "contributing", "copying", "dockerfile", "license", "makefile",
    "notice", "readme",
];

fn is_agent_skill_resource_path(path: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or_default();
    let directory = path.split('/').next().unwrap_or_default();
    let lower = path.to_lowercase();
    let by_extension = lower.rsplit('.').next().is_some_and(|ext| {
        ext != lower.as_str() && AGENT_SKILL_TEXT_EXTENSIONS.contains(&ext)
    });
    by_extension
        || AGENT_SKILL_TEXT_FILENAMES.contains(&filename.to_lowercase().as_str())
        || (!filename.contains('.')
            && matches!(directory, "references" | "scripts" | "templates"))
}

fn is_skill_companion(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("skills/") else {
        return false;
    };
    let Some((_dir, file)) = rest.split_once('/') else {
        return false;
    };
    file != "SKILL.md" && !file.is_empty()
}

fn is_skill_text_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    ["md", "mdx", "txt", "json", "yaml", "yml", "csv"]
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

fn file_byte_limit(path: &str) -> usize {
    if MANIFESTS.contains(&path)
        || path == "mcp.json"
        || path == ".mcp.json"
        || is_skill_document_path(path)
        || is_agent_file(path).is_some()
        || is_command_file(path).is_some()
    {
        MAX_FILE_BYTES
    } else if is_agent_skill_resource_path(path) {
        MAX_SKILL_RESOURCE_BYTES
    } else {
        MAX_FILE_BYTES
    }
}

/// The files a preview downloads; everything else is only listed.
fn is_fetched_component(path: &str) -> bool {
    MANIFESTS.contains(&path)
        || path == "mcp.json"
        || path == ".mcp.json"
        || (path.starts_with("skills/")
            && path.ends_with("/SKILL.md")
            && path.matches('/').count() == 2)
        || (is_skill_companion(path) && is_skill_text_file(path))
        || is_agent_file(path).is_some()
        || is_command_file(path).is_some()
}

/// Agent Skills resources the skill body references, matching the
/// TypeScript `referencedSkillResources` token rules.
fn referenced_skill_resources(body: &str, siblings: &[String]) -> Vec<String> {
    const RESOURCE_DIRS: [&str; 4] = ["assets", "references", "scripts", "templates"];
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mentioned: HashSet<&str> = RESOURCE_DIRS
        .iter()
        .copied()
        .filter(|dir| {
            // (?:^|[^\w./-])(?:\./|\{baseDir\}/)?dir/(?=$|[^\w./-]|\.(?:$|\s))
            let needle = format!("{dir}/");
            let bytes: Vec<char> = body.chars().collect();
            let nchars: Vec<char> = needle.chars().collect();
            let mut i = 0;
            while i + nchars.len() <= bytes.len() {
                if bytes[i..i + nchars.len()] == nchars[..] {
                    let before_ok = if i == 0 {
                        true
                    } else {
                        let prev = bytes[i - 1];
                        !is_word(prev) && prev != '.' && prev != '/' && prev != '-'
                    };
                    let after_idx = i + nchars.len();
                    let after_ok = after_idx >= bytes.len()
                        || {
                            let next = bytes[after_idx];
                            (!is_word(next) && next != '.' && next != '/' && next != '-')
                                || (next == '.'
                                    && (after_idx + 1 >= bytes.len()
                                        || bytes[after_idx + 1].is_whitespace()))
                        };
                    if before_ok && after_ok {
                        return true;
                    }
                }
                i += 1;
            }
            false
        })
        .collect();

    let local_body = body.replace("{baseDir}/", "./");
    let mut tokens: HashSet<String> = HashSet::new();
    let split_sets: [fn(char) -> bool; 4] = [
        |c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}'),
        |c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '<' | '>'),
        |c: char| matches!(c, '`' | '"' | '(' | ')' | '<' | '>'),
        |c: char| matches!(c, '`' | '"' | '<' | '>'),
    ];
    for is_delim in split_sets {
        for raw_token in local_body.split(is_delim) {
            let raw = raw_token.trim().strip_prefix("./").unwrap_or(raw_token.trim());
            let without_fragment = raw.split('#').next().unwrap_or(raw);
            let stripped = without_fragment.trim_end_matches(['.', ',', ';', ':', '!', '?']);
            tokens.insert(raw.to_string());
            tokens.insert(without_fragment.to_string());
            tokens.insert(stripped.to_string());
        }
    }
    let explicitly_named: HashSet<&String> = siblings
        .iter()
        .filter(|path| tokens.contains(*path) || tokens.contains(&encode_uri(path)))
        .collect();
    let references_scripts = explicitly_named
        .iter()
        .any(|p| p.starts_with("scripts/"));

    siblings
        .iter()
        .filter(|path| {
            let first = path.split('/').next().unwrap_or_default();
            explicitly_named.contains(*path)
                || mentioned.contains(first)
                || (references_scripts
                    && first == "scripts"
                    && is_agent_skill_resource_path(path))
        })
        .cloned()
        .collect()
}

/// Percent-encode like JS `encodeURI` (non-ASCII and query-reserved kept).
fn encode_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'-' | b'_'
                    | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' | b'#'
            )
            || b >= 0x80;
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSkillMd {
    pub name: String,
    pub description: String,
    pub body: String,
}

fn is_fence_line(line: &str) -> bool {
    let t = line.trim();
    t == "---"
        || (t.starts_with("---")
            && t[3..].chars().all(|c| c == ' ' || c == '\t')
            && !t[3..].contains('-'))
}

fn parse_yaml_scalar(raw: &str) -> String {
    let v = raw.trim();
    if let Some(rest) = v.strip_prefix('"') {
        // JSON-style double-quoted scalar (also YAML double-quoted for the
        // common escapes). Unterminated falls back to the raw inner text.
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' => return out,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                },
                other => out.push(other),
            }
        }
        out
    } else if let Some(rest) = v.strip_prefix('\'') {
        match rest.strip_suffix('\'') {
            Some(inner) => inner.replace("''", "'"),
            None => rest.to_string(),
        }
    } else {
        // Plain scalar: a separated comment ends it.
        let mut end = v.len();
        let bytes = v.as_bytes();
        for i in 1..bytes.len() {
            if bytes[i] == b'#' && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
                end = i;
                break;
            }
        }
        v[..end].trim().to_string()
    }
}

/// Top-level YAML subset parse for skill frontmatter: `key: value` lines,
/// block scalars, quoted and plain scalars. Nested values read as empty.
fn parse_frontmatter_subset(text: &str) -> BTreeMap<String, String> {
    // The TypeScript parser rewrites `name: null` / `description: null` to
    // the string "null" before parsing; keep that behavior.
    let mut prepared = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim_end();
        let rewritten = ["name", "description"].iter().find_map(|key| {
            let prefix = format!("{key}:");
            let rest = trimmed.strip_prefix(&prefix)?;
            let value = rest.trim_matches(|c| c == ' ' || c == '\t');
            (value == "null").then(|| format!("{prefix} \"null\""))
        });
        prepared.push_str(rewritten.as_deref().unwrap_or(line));
        prepared.push('\n');
    }

    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let lines: Vec<&str> = prepared.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.trim().is_empty() || line.starts_with([' ', '\t']) {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || key.contains(|c: char| c.is_whitespace() || c == ':') {
            continue;
        }
        let value = rest.trim();
        if value == "|" || value == ">" || value.starts_with("|-") || value.starts_with(">-")
            || value.starts_with("|+") || value.starts_with(">+") {
            let literal = value.starts_with('|');
            let mut block: Vec<String> = Vec::new();
            let mut base_indent: Option<usize> = None;
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() {
                    block.push(String::new());
                    i += 1;
                    continue;
                }
                let indent = next.len() - next.trim_start().len();
                let base = *base_indent.get_or_insert(indent);
                if indent < base {
                    break;
                }
                block.push(next[base.min(next.len())..].to_string());
                i += 1;
            }
            while block.last().is_some_and(|l| l.is_empty()) {
                block.pop();
            }
            let joined = if literal {
                block.join("\n")
            } else {
                block.join(" ")
            };
            out.insert(key.to_string(), joined);
        } else if value.is_empty() {
            out.insert(key.to_string(), String::new());
        } else {
            out.insert(key.to_string(), parse_yaml_scalar(value));
        }
    }
    out
}

/// Requires YAML frontmatter with `name` and `description` (TypeScript
/// `parseSkillMd`, subset parser; error texts match).
pub fn parse_skill_md(content: &str) -> Result<ParsedSkillMd, String> {
    let trimmed = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = trimmed.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    if !is_fence_line(first.trim_end_matches(['\n', '\r'])) {
        return Err("SKILL.md must start with YAML frontmatter (--- ... ---).".to_string());
    }
    let mut frontmatter = String::new();
    let mut body_start: Option<usize> = None;
    let mut consumed = first.len();
    for line in lines {
        consumed += line.len();
        if is_fence_line(line.trim_end_matches(['\n', '\r'])) {
            body_start = Some(consumed);
            break;
        }
        frontmatter.push_str(line);
    }
    let Some(body_start) = body_start else {
        return Err("SKILL.md must start with YAML frontmatter (--- ... ---).".to_string());
    };
    let body = trimmed[body_start..]
        .strip_prefix("\r\n")
        .or_else(|| trimmed[body_start..].strip_prefix('\n'))
        .unwrap_or(&trimmed[body_start..])
        .to_string();
    let fields = parse_frontmatter_subset(&frontmatter);
    let name = fields.get("name").map(|v| v.trim().to_string()).unwrap_or_default();
    let description = fields
        .get("description")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return Err("SKILL.md frontmatter requires name.".to_string());
    }
    if description.is_empty() {
        return Err("SKILL.md frontmatter requires description.".to_string());
    }
    if name.chars().count() > 80 {
        return Err("Skill name must be at most 80 characters.".to_string());
    }
    if description.chars().count() > 2000 {
        return Err("Skill description must be at most 2000 characters.".to_string());
    }
    Ok(ParsedSkillMd {
        name,
        description,
        body,
    })
}

fn yaml_scalar_needs_quotes(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let first = value.chars().next().unwrap_or_default();
    matches!(
        first,
        '!' | '&' | '*' | '?' | '|' | '>' | '%' | '@' | '`' | '"' | '\'' | '#' | ',' | '[' | ']'
            | '{' | '}' | '-' | ':'
    ) || value.contains(": ")
        || value.contains(" #")
        || value.ends_with(':')
        || value.chars().any(|c| (c as u32) < 0x20)
        || matches!(value, "true" | "false" | "null" | "~" | "True" | "False" | "Null")
        || value.parse::<f64>().is_ok()
}

fn yaml_scalar(value: &str) -> String {
    if yaml_scalar_needs_quotes(value) {
        serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
    } else {
        value.to_string()
    }
}

/// Build SKILL.md with stable key order (name, description, then the rest
/// alphabetically). Only name/description are emitted by the plugin paths.
pub fn build_skill_md(name: &str, description: &str, body: &str) -> Result<String, String> {
    let name = name.trim();
    let description = description.trim();
    if name.is_empty() {
        return Err("Skill name is required.".to_string());
    }
    if description.is_empty() {
        return Err("Skill description is required.".to_string());
    }
    if name.chars().count() > 80 {
        return Err("Skill name must be at most 80 characters.".to_string());
    }
    if description.chars().count() > 2000 {
        return Err("Skill description must be at most 2000 characters.".to_string());
    }
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    let body = if body.starts_with('\n') {
        body.to_string()
    } else {
        format!("\n{body}")
    };
    Ok(format!(
        "---\nname: {}\ndescription: {}\n---\n{}",
        yaml_scalar(name),
        yaml_scalar(description),
        body
    ))
}

fn find_builtin_skill(name: &str) -> bool {
    let needle = name.trim().to_lowercase();
    !needle.is_empty()
        && BUILTIN_SKILL_NAMES
            .iter()
            .any(|b| b.trim().to_lowercase() == needle)
}

fn companion_refusal(companions: &[(String, String)]) -> Option<String> {
    if companions.iter().any(|(p, _)| !is_agent_skill_resource_path(p)) {
        return Some("Skills with binary or unsupported files are not supported".to_string());
    }
    if companions.len() > MAX_AGENT_SKILL_FILES {
        return Some("Skill has too many files".to_string());
    }
    if companions.iter().any(|(_, t)| t == UNREADABLE_FILE) {
        return Some("Skills with links or submodules are not supported".to_string());
    }
    if companions.iter().any(|(_, t)| t == OVERSIZED_FILE) {
        return Some("Skill files are too large".to_string());
    }
    let bytes: usize = companions.iter().map(|(_, t)| t.len()).sum();
    if bytes > MAX_AGENT_SKILL_FILES_BYTES {
        return Some("Skill files are too large".to_string());
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_skills(
    files: &BTreeMap<String, String>,
    skipped: &mut Vec<PluginSkippedEntry>,
    names: &mut HashSet<String>,
    agent_skill_bundle: bool,
) -> Vec<PluginSkillEntry> {
    let mut skills = Vec::new();
    let documents: HashSet<String> = files
        .keys()
        .filter(|p| is_skill_document_path(p))
        .cloned()
        .collect();
    for (path, content) in files {
        if !is_skill_document_path(path)
            || (!agent_skill_bundle
                && !(path.starts_with("skills/")
                    && path.ends_with("/SKILL.md")
                    && path.matches('/').count() == 2))
        {
            continue;
        }
        if [UNFETCHED_FILE, OVERSIZED_FILE, UNREADABLE_FILE].contains(&content.as_str()) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::SkillInvalid,
                name: path.clone(),
                reason: "Skill content is unavailable or exceeds import limits".to_string(),
            });
            continue;
        }
        let parsed = match parse_skill_md(content) {
            Ok(p) => p,
            Err(error) => {
                skipped.push(PluginSkippedEntry {
                    kind: SkippedKind::SkillInvalid,
                    name: path.clone(),
                    reason: error,
                });
                continue;
            }
        };
        if names.contains(&parsed.name.to_lowercase()) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::SkillInvalid,
                name: parsed.name.clone(),
                reason: "Another skill in this catalog has the same name".to_string(),
            });
            continue;
        }
        let folder = skill_folder(path);
        let companions: Vec<(String, String)> = files
            .iter()
            .filter(|(p, _)| owned_by_skill(p, path, &documents))
            .map(|(p, text)| {
                let rel = if folder.is_empty() {
                    p.clone()
                } else {
                    p[folder.len()..].to_string()
                };
                (rel, text.clone())
            })
            .collect();
        let required: HashSet<String> = referenced_skill_resources(
            &parsed.body,
            &companions.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        )
        .into_iter()
        .collect();
        let missing = companions.iter().any(|(rel, text)| {
            required.contains(rel)
                && [UNFETCHED_FILE, UNREADABLE_FILE, OVERSIZED_FILE].contains(&text.as_str())
        });
        if missing {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::SkillInvalid,
                name: parsed.name.clone(),
                reason: "The skill references companion files that are unavailable or exceed the import limits"
                    .to_string(),
            });
            continue;
        }
        let stored: Vec<(String, String)> = companions
            .into_iter()
            .filter(|(_, text)| {
                if agent_skill_bundle {
                    ![UNFETCHED_FILE, UNREADABLE_FILE, OVERSIZED_FILE].contains(&text.as_str())
                } else {
                    text.as_str() != UNFETCHED_FILE
                }
            })
            .collect();
        if let Some(refusal) = companion_refusal(&stored) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::SkillInvalid,
                name: parsed.name.clone(),
                reason: refusal,
            });
            continue;
        }
        names.insert(parsed.name.to_lowercase());
        skills.push(PluginSkillEntry {
            name: parsed.name,
            description: parsed.description,
            content: content.clone(),
            files: stored.into_iter().collect(),
        });
    }
    skills
}

/// A sub-agent becomes a skill that hands its task to `run_subagent`.
fn collect_agents(
    files: &BTreeMap<String, String>,
    skipped: &mut Vec<PluginSkippedEntry>,
    names: &mut HashSet<String>,
) -> Vec<PluginSkillEntry> {
    let mut out = Vec::new();
    for (path, content) in files {
        if is_agent_file(path).is_none() {
            continue;
        }
        let parsed = match parse_skill_md(content) {
            Ok(p) => p,
            Err(error) => {
                skipped.push(PluginSkippedEntry {
                    kind: SkippedKind::SkillInvalid,
                    name: path.clone(),
                    reason: error,
                });
                continue;
            }
        };
        if names.contains(&parsed.name.to_lowercase()) {
            continue;
        }
        names.insert(parsed.name.to_lowercase());
        let built = build_skill_md(
            &parsed.name,
            &parsed.description,
            &format!(
                "Run this as a helper: call run_subagent with name \"{}\", the task to do, and everything below as its instructions.\n\n{}",
                parsed.name, parsed.body
            ),
        )
        .unwrap_or_else(|_| content.clone());
        out.push(PluginSkillEntry {
            name: parsed.name,
            description: parsed.description,
            content: built,
            files: BTreeMap::new(),
        });
    }
    out
}

/// Slash commands are prompt templates, which is what a skill invoked with
/// /name already is.
fn collect_commands(
    files: &BTreeMap<String, String>,
    names: &mut HashSet<String>,
    skipped: &mut Vec<PluginSkippedEntry>,
) -> Vec<PluginSkillEntry> {
    let mut out = Vec::new();
    for (path, content) in files {
        let Some(name) = is_command_file(path) else {
            continue;
        };
        if names.contains(&name.to_lowercase()) {
            continue;
        }
        // Extract leading frontmatter block if present.
        let (front, rest) = extract_frontmatter_block(content);
        let (body, front_description) = match &front {
            Some(front_text) => {
                match parse_skill_md(&format!("---\nname: {name}\n{front_text}---\n{rest}")) {
                    Ok(parsed) => (parsed.body.clone(), parsed.description.clone()),
                    Err(_) => (content.clone(), String::new()),
                }
            }
            None => (content.clone(), String::new()),
        };
        let first_line = body
            .lines()
            .map(|l| l.trim_start_matches('#').trim_start_matches(' ').trim().to_string())
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let description = {
            let d = if front_description.is_empty() {
                first_line.clone()
            } else {
                front_description
            };
            if d.is_empty() { name.clone() } else { d }
        };
        let trimmed_desc: String = description.chars().take(2000).collect();
        let skill_body = if body.contains("$ARGUMENTS") {
            format!("$ARGUMENTS is whatever the user wrote after /{name}.\n\n{body}")
        } else {
            body.clone()
        };
        match build_skill_md(&name, &trimmed_desc, &skill_body) {
            Ok(skill) => {
                names.insert(name.to_lowercase());
                out.push(PluginSkillEntry {
                    name,
                    description: trimmed_desc,
                    content: skill,
                    files: BTreeMap::new(),
                });
            }
            Err(error) => {
                skipped.push(PluginSkippedEntry {
                    kind: SkippedKind::SkillInvalid,
                    name: path.clone(),
                    reason: error,
                });
            }
        }
    }
    out
}

fn extract_frontmatter_block(content: &str) -> (Option<String>, String) {
    let stripped = content.strip_prefix("---\n").or_else(|| content.strip_prefix("---\r\n"));
    let Some(after_open) = stripped else {
        return (None, content.to_string());
    };
    // Find closing fence line.
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        offset += line.len();
        if is_fence_line(line.trim_end_matches(['\n', '\r'])) {
            return (
                Some(after_open[..offset - line.len()].to_string()),
                after_open[offset..].to_string(),
            );
        }
    }
    (None, content.to_string())
}

fn is_record(value: &serde_json::Value) -> bool {
    value.is_object()
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                        | b'_' | b'`' | b'|' | b'~'
                )
        })
}

/// Whether the endpoint query names a credential parameter.
fn has_sensitive_query(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return true;
    };
    url.query_pairs().any(|(name, _)| {
        let n = name.to_lowercase();
        n.contains("auth")
            || n.contains("credential")
            || n.contains("key")
            || n.contains("password")
            || n.contains("secret")
            || n.contains("token")
    })
}

fn catalog_vendor_only(endpoint: &str, headers: &BTreeMap<String, String>) -> bool {
    let host = reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_lowercase();
    CATALOG_VENDOR_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
        || headers.keys().any(|key| {
            let lower = key.to_lowercase();
            lower.starts_with("x-cursor-") || lower.starts_with("x-grok-") || lower.starts_with("x-xai-")
        })
}

fn collect_mcp_servers(
    files: &BTreeMap<String, String>,
    schema: Option<&str>,
    skipped: &mut Vec<PluginSkippedEntry>,
) -> Vec<PluginMcpServerEntry> {
    let path = if schema.is_some() || files.contains_key("mcp.json") {
        "mcp.json"
    } else {
        ".mcp.json"
    };
    let Some(raw) = files.get(path) else {
        return Vec::new();
    };
    let doc: Option<serde_json::Value> = serde_json::from_str(raw).ok();
    let servers_obj: Option<serde_json::Map<String, serde_json::Value>> = match &doc {
        Some(v) if is_record(v) => {
            let obj = v.as_object().unwrap();
            match obj.get("mcpServers") {
                Some(inner) if is_record(inner) => Some(inner.as_object().unwrap().clone()),
                _ => Some(obj.clone()),
            }
        }
        _ => None,
    };
    let Some(servers) = servers_obj else {
        skipped.push(PluginSkippedEntry {
            kind: SkippedKind::McpInvalid,
            name: path.to_string(),
            reason: "Invalid MCP configuration".to_string(),
        });
        return Vec::new();
    };
    let mut out: Vec<PluginMcpServerEntry> = Vec::new();
    for (name, entry) in &servers {
        if name == "$schema" {
            continue;
        }
        if !is_record(entry) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::McpInvalid,
                name: name.clone(),
                reason: "Server must be an object".to_string(),
            });
            continue;
        }
        let obj = entry.as_object().unwrap();
        let type_value = obj.get("type").cloned().unwrap_or(serde_json::Value::Null);
        let transport_raw: Option<String> = match &type_value {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Null => {
                if obj.contains_key("command") {
                    Some("stdio".to_string())
                } else if obj.contains_key("url") {
                    Some("http".to_string())
                } else {
                    None
                }
            }
            _ => None,
        };
        if transport_raw.as_deref() == Some("stdio") {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::McpStdio,
                name: name.clone(),
                reason: "Local MCP execution is disabled".to_string(),
            });
            continue;
        }
        let transport = match transport_raw.as_deref() {
            Some("sse") => McpTransport::Sse,
            Some("streamable-http") | Some("http") => McpTransport::StreamableHttp,
            _ => {
                skipped.push(PluginSkippedEntry {
                    kind: SkippedKind::UnsupportedTransport,
                    name: name.clone(),
                    reason: "Unsupported MCP transport".to_string(),
                });
                continue;
            }
        };
        let endpoint = obj.get("url").and_then(|v| v.as_str()).unwrap_or_default();
        let headers_value = obj.get("headers").cloned().unwrap_or(serde_json::Value::Object(Default::default()));
        // Bounded McpServerConfigInput re-validation (slug/name are fixed
        // valid constants in the TypeScript call).
        let headers_obj = headers_value.as_object();
        let config_valid = {
            let url_ok = endpoint.chars().count() <= 2048
                && !endpoint.ends_with('#')
                && reqwest::Url::parse(endpoint).is_ok_and(|u| {
                    u.username().is_empty()
                        && u.password().is_none()
                        && u.fragment().is_none()
                        && matches!(u.scheme(), "https" | "http")
                });
            let headers_ok = headers_obj.is_some_and(|h| {
                h.len() <= 32
                    && h.iter().all(|(k, v)| {
                        valid_header_name(k)
                            && v.as_str().is_some_and(|s| {
                                s.chars().count() <= 4096
                                    && !s.contains('\r')
                                    && !s.contains('\n')
                            })
                    })
            });
            url_ok && headers_ok
        };
        let entry_json = serde_json::to_string(entry).unwrap_or_default();
        if !config_valid
            || entry_json.contains("${")
            || !endpoint.starts_with("https://")
        {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::McpInvalid,
                name: name.clone(),
                reason: "Invalid endpoint/headers or unresolved credential placeholders".to_string(),
            });
            continue;
        }
        let headers: BTreeMap<String, String> = headers_obj
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
            .collect();
        let header_names_lower: HashSet<String> =
            headers.keys().map(|k| k.to_lowercase()).collect();
        if has_sensitive_query(endpoint) || header_names_lower.len() != headers.len() {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::McpInvalid,
                name: name.clone(),
                reason: "Unsafe endpoint query or invalid headers".to_string(),
            });
            continue;
        }
        if obj.contains_key("auth") || catalog_vendor_only(endpoint, &headers) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::McpInvalid,
                name: name.clone(),
                reason: "Works only in the catalog's own app".to_string(),
            });
            continue;
        }
        out.push(PluginMcpServerEntry {
            name: name.clone(),
            transport,
            endpoint: endpoint.to_string(),
            headers,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn unsupported_parts(paths: &[String]) -> Vec<String> {
    let mut parts = BTreeSet::new();
    for path in paths {
        let first = path.split('/').next().unwrap_or_default();
        if UNSUPPORTED_DIRS.contains(&first) {
            parts.insert(format!("{first}/"));
        }
        if path == ".lsp.json" {
            parts.insert(path.clone());
        }
    }
    parts.into_iter().collect()
}

/// Editor-only parts and unknown manifest fields never ran here, so leaving
/// them out loses nothing.
pub fn installs_in_part(plugin: &ParsedPlugin) -> bool {
    plugin.skipped.iter().any(|s| {
        !matches!(
            s.kind,
            SkippedKind::UnsupportedField | SkippedKind::EditorOnly
        )
    })
}

/// Rewrites host-app branding from upstream registries so descriptions read
/// naturally here.
pub fn normalize_plugin_description(description: &str) -> String {
    // JS: replace(/(?<!\/)\bGrok\s+Bot\b/gi, "your bot")
    let mut out = String::with_capacity(description.len());
    let lower = description.to_lowercase();
    let bytes = description.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if lower[i..].starts_with("grok")
            && (i == 0 || bytes[i - 1] != b'/')
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let after = &lower[i + 4..];
            let ws_len = after.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum::<usize>();
            if ws_len > 0 && after[ws_len..].starts_with("bot") {
                let end = i + 4 + ws_len + 3;
                let boundary_ok = end >= bytes.len()
                    || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
                if boundary_ok {
                    out.push_str("your bot");
                    i = end;
                    continue;
                }
            }
        }
        let ch_len = description[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&description[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn sha256_json(value: &serde_json::Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn is_unreadable_component(path: &str) -> bool {
    if path == "mcp.json"
        || path == ".mcp.json"
        || path == "plugin.json"
        || [
            "skills/",
            "agents/",
            "commands/",
        ]
        .iter()
        .any(|p| path.starts_with(p) && !path[p.len()..].contains('/'))
    {
        return true;
    }
    // .<app>-plugin/plugin.json or .<app>-plugin
    if let Some(rest) = path.strip_prefix('.') {
        if let Some((app, tail)) = rest.split_once('/') {
            return tail == "plugin.json"
                && !app.is_empty()
                && app.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        }
        return !rest.is_empty()
            && !rest.contains('/')
            && rest.ends_with("-plugin")
            && rest[..rest.len() - 7]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '-');
    }
    false
}

fn valid_manifest_name(name: &str) -> bool {
    // ^(?!.*(\-\-|\.\.))[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$
    if name.is_empty() || name.len() > 64 || name.contains("--") || name.contains("..") {
        return false;
    }
    let first = name.chars().next().unwrap_or_default();
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    {
        return false;
    }
    let last = name.chars().last().unwrap_or_default();
    name.len() == 1 || last.is_ascii_lowercase() || last.is_ascii_digit()
}

/// Pure parser; inputs are regular-file content already constrained by
/// acquisition.
pub fn parse_plugin_directory(
    input_files: &[PluginRepoFile],
    resolved_sha: &str,
    fallback_name: Option<&str>,
) -> Result<ParsedPlugin, String> {
    if !is_full_sha(resolved_sha) {
        return Err("Plugin requires a full resolved commit SHA".to_string());
    }
    if input_files.len() > MAX_TREE_ENTRIES {
        return Err("Plugin directory has too many files".to_string());
    }
    let has_manifest_any = input_files.iter().any(|f| MANIFESTS.contains(&f.path.as_str()));
    let max_bytes = if has_manifest_any { MAX_BYTES } else { MAX_CATALOG_BYTES };
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut blob_shas: HashMap<String, String> = HashMap::new();
    let mut bytes: usize = 0;
    for file in input_files {
        let path = safe_path(&file.path)?;
        let is_marker = matches!(
            file.content.as_str(),
            OVERSIZED_FILE | UNREADABLE_FILE | UNFETCHED_FILE | PREVIEW_COMPANION_FILE
        );
        let file_bytes = if is_marker { 0 } else { file.content.len() };
        bytes += file_bytes;
        if file_bytes > file_byte_limit(&path) || bytes > max_bytes {
            return Err("Plugin content is too large".to_string());
        }
        if files.contains_key(&path) {
            return Err("Plugin contains duplicate file paths".to_string());
        }
        files.insert(path.clone(), file.content.clone());
        if let Some(sha) = &file.blob_sha {
            blob_shas.insert(path, sha.clone());
        }
    }
    let manifest_path = MANIFESTS.iter().find(|p| files.contains_key(**p));
    let agent_skill_bundle = manifest_path.is_none();
    if agent_skill_bundle
        && files.keys().any(|p| {
            // ^\.[^/]+-plugin\/plugin\.json$
            p.starts_with('.')
                && p.ends_with("-plugin/plugin.json")
                && p[1..p.len() - 17].chars().all(|c| c != '/')
                && p.len() > 18
        })
    {
        return Err("Unsupported plugin manifest".to_string());
    }

    #[derive(Default)]
    struct Manifest {
        name: String,
        version: Option<String>,
        description: String,
        author: Option<String>,
        homepage: Option<String>,
        repository: Option<String>,
        license: Option<String>,
        keywords: Vec<String>,
    }
    let mut manifest = Manifest::default();
    let mut format = "agent-skills".to_string();
    let mut schema: Option<String> = None;
    let mut raw_manifest_keys: Vec<String> = Vec::new();
    if let Some(manifest_path) = manifest_path {
        let raw_text = files.get(*manifest_path).cloned().unwrap_or_default();
        let raw: serde_json::Value = serde_json::from_str(&raw_text)
            .map_err(|e| e.to_string())?;
        let Some(obj) = raw.as_object() else {
            return Err("Plugin manifest must be an object".to_string());
        };
        raw_manifest_keys = obj.keys().cloned().collect();
        format = if *manifest_path == "plugin.json" {
            "agent-plugins".to_string()
        } else {
            LEGACY_MANIFESTS
                .iter()
                .find(|(p, _)| *p == *manifest_path)
                .map(|(_, f)| f.to_string())
                .unwrap_or_default()
        };
        let schema_value = if format == "agent-plugins" {
            obj.get("$schema").and_then(|v| v.as_str())
        } else {
            None
        };
        if format == "agent-plugins"
            && !schema_value.is_some_and(|s| SCHEMAS.contains(&s))
        {
            return Err("Unsupported Agent Plugins schema".to_string());
        }
        schema = schema_value.map(str::to_string);
        let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or_default();
        if !valid_manifest_name(name) {
            return Err("Plugin manifest has invalid metadata or name".to_string());
        }
        let opt_str = |key: &str| obj.get(key).and_then(|v| v.as_str()).map(str::to_string);
        manifest.name = name.to_string();
        manifest.version = opt_str("version");
        manifest.description = opt_str("description").unwrap_or_default();
        manifest.author = obj
            .get("author")
            .and_then(|v| v.as_object())
            .and_then(|a| a.get("name"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        manifest.homepage = opt_str("homepage");
        manifest.repository = opt_str("repository");
        manifest.license = opt_str("license");
        manifest.keywords = obj
            .get("keywords")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        // Bounded manifestSchema check: string fields when present.
        let bad_type = ["version", "description", "homepage", "repository", "license"]
            .iter()
            .any(|k| obj.get(*k).is_some_and(|v| !v.is_string()));
        let bad_author = obj.get("author").is_some_and(|a| {
            !a.is_object()
                || ["name", "email", "url"]
                    .iter()
                    .any(|k| a.get(*k).is_some_and(|v| !v.is_string()))
        });
        let bad_keywords = obj
            .get("keywords")
            .is_some_and(|v| !v.as_array().is_some_and(|arr| arr.iter().all(|x| x.is_string())));
        if bad_type || bad_author || bad_keywords {
            return Err("Plugin manifest has invalid metadata or name".to_string());
        }
    } else {
        let skill_paths: Vec<String> = files
            .keys()
            .filter(|p| is_skill_document_path(p))
            .cloned()
            .collect();
        if skill_paths.is_empty() {
            return Err("No plugin manifest or Agent Skills files found".to_string());
        }
        let inferred = if skill_paths.len() == 1 {
            skill_folder(&skill_paths[0])
                .rsplit('/')
                .find(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let raw_name = fallback_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(inferred)
            .unwrap_or_else(|| "skills".to_string());
        let lowered = raw_name.to_lowercase();
        let replaced: String = lowered
            .chars()
            .map(|c| {
                if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = replaced.trim_start_matches('-').trim_end_matches('-');
        let name: String = trimmed.chars().take(64).collect();
        if name.is_empty() {
            return Err("Could not infer a name for this skill bundle".to_string());
        }
        manifest.name = name;
    }

    let mut skipped: Vec<PluginSkippedEntry> = Vec::new();
    if schema.is_some() {
        const KNOWN: [&str; 10] = [
            "$schema", "extensions", "name", "version", "description", "author", "homepage",
            "repository", "license", "keywords",
        ];
        for key in &raw_manifest_keys {
            if !KNOWN.contains(&key.as_str()) {
                skipped.push(PluginSkippedEntry {
                    kind: SkippedKind::UnsupportedField,
                    name: key.clone(),
                    reason: "Unknown manifest field ignored".to_string(),
                });
            }
        }
    }
    if !agent_skill_bundle {
        for name in unsupported_parts(&files.keys().cloned().collect::<Vec<_>>()) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::EditorOnly,
                name,
                reason: "Runs only inside an editor".to_string(),
            });
        }
    }
    for (path, content) in &files {
        if content == UNREADABLE_FILE && is_unreadable_component(path) {
            skipped.push(PluginSkippedEntry {
                kind: SkippedKind::SkillInvalid,
                name: path.clone(),
                reason: "Links and submodules are not supported".to_string(),
            });
        }
    }

    let mut names: HashSet<String> = HashSet::new();
    let mut parsed_skills = collect_skills(&files, &mut skipped, &mut names, agent_skill_bundle);
    if !agent_skill_bundle {
        parsed_skills.extend(collect_agents(&files, &mut skipped, &mut names));
        parsed_skills.extend(collect_commands(&files, &mut names, &mut skipped));
    }
    let mut skills: Vec<PluginSkillEntry> = Vec::new();
    let mut builtin_names: Vec<String> = Vec::new();
    for skill in parsed_skills {
        if find_builtin_skill(&skill.name) {
            builtin_names.push(skill.name);
        } else {
            skills.push(skill);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));

    let sorted: Vec<(String, String)> = files.iter().map(|(p, c)| (p.clone(), c.clone())).collect();
    let canonical = serde_json::Value::Array(
        sorted
            .iter()
            .map(|(p, c)| {
                let v = blob_shas
                    .get(p)
                    .map(|s| format!("blob:{s}"))
                    .unwrap_or_else(|| c.clone());
                serde_json::Value::Array(vec![
                    serde_json::Value::String(p.clone()),
                    serde_json::Value::String(v),
                ])
            })
            .collect(),
    );
    let sorted_value = serde_json::Value::Array(
        sorted
            .iter()
            .map(|(p, c)| {
                serde_json::Value::Array(vec![
                    serde_json::Value::String(p.clone()),
                    serde_json::Value::String(c.clone()),
                ])
            })
            .collect(),
    );
    let legacy_digest = if !blob_shas.is_empty()
        && sorted.iter().all(|(_, c)| c != PREVIEW_COMPANION_FILE)
    {
        Some(sha256_json(&sorted_value))
    } else {
        None
    };
    let mcp_servers = if agent_skill_bundle {
        Vec::new()
    } else {
        collect_mcp_servers(&files, schema.as_deref(), &mut skipped)
    };

    Ok(ParsedPlugin {
        format,
        name: manifest.name,
        version: manifest.version,
        description: normalize_plugin_description(&manifest.description),
        author: manifest.author,
        homepage: manifest.homepage,
        repository: manifest.repository,
        license: manifest.license,
        keywords: manifest.keywords,
        resolved_sha: resolved_sha.to_string(),
        digest: sha256_json(&canonical),
        legacy_digest,
        skills,
        mcp_servers,
        skipped,
        builtin_names,
    })
}

/// Bounded text reader seam (the TypeScript `PluginTextReader`). The
/// production reader lives in the API layer; tests inject a fake.
pub trait PluginTextReader: Send + Sync {
    fn read<'a>(
        &'a self,
        url: String,
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
}

#[derive(Clone, Debug)]
struct TreeEntry {
    path: String,
    absolute_path: String,
    size: Option<usize>,
    sha: Option<String>,
}

fn git_blob_sha1(body: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", body.len()));
    hasher.update(body.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Fetches a public GitHub repo's bounded component files (the TypeScript
/// `fetchGitHubRepo`). Downloads run sequentially; limits match.
pub async fn fetch_github_repo(
    reader: &dyn PluginTextReader,
    source: &PluginSourceRef,
    preview_only: bool,
) -> Result<(Vec<PluginRepoFile>, String), String> {
    let url = reqwest::Url::parse(&source.git_url)
        .map_err(|_| "Only public github.com plugin sources are supported right now".to_string())?;
    if !url.host_str().is_some_and(|h| h.eq_ignore_ascii_case("github.com")) {
        return Err("Only public github.com plugin sources are supported right now".to_string());
    }
    let repo = url.path().to_string();
    let mut commits_url = format!("https://api.github.com/repos{repo}/commits?per_page=1");
    if let Some(r) = &source.ref_ {
        commits_url.push_str(&format!("&sha={}", percent_encode_component(r)));
    }
    let commit_text = reader.read(commits_url, 512_000).await?;
    let commits: serde_json::Value =
        serde_json::from_str(&commit_text).map_err(|e| e.to_string())?;
    let first = commits.as_array().and_then(|a| a.first()).cloned();
    let sha = first
        .as_ref()
        .and_then(|c| c.get("sha"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !is_full_sha(&sha) {
        return Err("Could not resolve plugin commit SHA".to_string());
    }
    if let Some(r) = &source.ref_
        && is_full_sha(r)
        && r != &sha
    {
        return Err("Plugin commit SHA did not match the requested pin".to_string());
    }
    let tree_sha = first
        .as_ref()
        .and_then(|c| c.get("commit"))
        .and_then(|c| c.get("tree"))
        .and_then(|t| t.get("sha"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !is_full_sha(&tree_sha) {
        return Err("Could not resolve plugin tree".to_string());
    }
    let tree_text = reader
        .read(
            format!("https://api.github.com/repos{repo}/git/trees/{tree_sha}?recursive=1"),
            MAX_BYTES,
        )
        .await?;
    let tree: serde_json::Value = serde_json::from_str(&tree_text).map_err(|e| e.to_string())?;
    if tree.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false)
        || !tree.get("tree").is_some_and(|v| v.is_array())
    {
        return Err("Plugin repository tree is incomplete".to_string());
    }
    let prefix = source.subdir.as_ref().map(|s| format!("{s}/")).unwrap_or_default();
    #[derive(Clone)]
    struct RawEntry {
        path: String,
        type_: String,
        mode: String,
        size: Option<usize>,
        sha: Option<String>,
    }
    let selected: Vec<RawEntry> = tree["tree"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            e.get("path")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p.starts_with(&prefix))
        })
        .filter_map(|e| {
            Some(RawEntry {
                path: e.get("path")?.as_str()?.to_string(),
                type_: e.get("type").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                mode: e.get("mode").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                size: e.get("size").and_then(|v| v.as_u64()).map(|n| n as usize),
                sha: e.get("sha").and_then(|v| v.as_str()).map(str::to_string),
            })
        })
        .collect();
    let mut entries: Vec<TreeEntry> = Vec::new();
    for entry in &selected {
        let rel = &entry.path[prefix.len()..];
        safe_path(rel)?;
        if entry.type_ == "blob" && entry.mode != "120000" {
            entries.push(TreeEntry {
                path: rel.to_string(),
                absolute_path: entry.path.clone(),
                size: entry.size,
                sha: entry.sha.clone(),
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    if entries.len() > MAX_TREE_ENTRIES {
        return Err("Plugin directory has too many files".to_string());
    }
    let listed_skill_documents: Vec<&TreeEntry> = entries
        .iter()
        .filter(|e| is_skill_document_path(&e.path))
        .collect();
    let has_manifest = entries.iter().any(|e| MANIFESTS.contains(&e.path.as_str()));
    let root_skill = listed_skill_documents.iter().find(|e| e.path == "SKILL.md");
    let single_skill_mode = !has_manifest && root_skill.is_some();
    let catalog_mode = !has_manifest
        && !single_skill_mode
        && listed_skill_documents.iter().any(|e| e.path != "SKILL.md");
    let skill_documents: Vec<&TreeEntry> = if has_manifest {
        listed_skill_documents
            .iter()
            .copied()
            .filter(|e| {
                e.path.starts_with("skills/")
                    && e.path.ends_with("/SKILL.md")
                    && e.path.matches('/').count() == 2
            })
            .collect()
    } else if single_skill_mode {
        root_skill.copied().into_iter().collect()
    } else {
        listed_skill_documents.clone()
    };
    let nested_folders: Vec<String> = if single_skill_mode {
        listed_skill_documents
            .iter()
            .filter(|e| root_skill.is_some_and(|r| e.path != r.path))
            .map(|e| skill_folder(&e.path))
            .collect()
    } else {
        Vec::new()
    };
    let inside_nested = |path: &str| nested_folders.iter().any(|f| path.starts_with(f.as_str()));
    if catalog_mode && skill_documents.len() > MAX_CATALOG_SKILLS {
        return Err("Skill catalog has too many skills".to_string());
    }

    let mut contents: HashMap<String, String> = HashMap::new();
    let mut companion_blob_shas: HashMap<String, String> = HashMap::new();
    let entry_by_path: HashMap<String, &TreeEntry> =
        entries.iter().map(|e| (e.path.clone(), e)).collect();
    for entry in &selected {
        let rel = &entry.path[prefix.len()..];
        if single_skill_mode && inside_nested(rel) {
            continue;
        }
        if entry.mode == "120000" || entry.type_ == "commit" {
            contents.insert(entry.path.clone(), UNREADABLE_FILE.to_string());
            continue;
        }
        if entry.type_ != "blob" {
            continue;
        }
        let belongs = skill_documents
            .iter()
            .any(|s| is_within_skill_folder(rel, &skill_folder(&s.path)));
        contents.insert(
            entry.path.clone(),
            if belongs { UNFETCHED_FILE.to_string() } else { String::new() },
        );
    }

    let mut total: usize = 0;
    let mut fetched: usize = 0;
    let mut wanted: Vec<String> = Vec::new();
    let add_wanted = |path: &str,
                          max_files: usize,
                          contents: &mut HashMap<String, String>,
                          fetched: &mut usize,
                          wanted: &mut Vec<String>|
     -> Result<bool, String> {
        let Some(entry) = entry_by_path.get(path) else {
            return Ok(false);
        };
        if entry.size.unwrap_or(0) > file_byte_limit(path) {
            if !has_manifest {
                contents.insert(entry.absolute_path.clone(), UNFETCHED_FILE.to_string());
                return Ok(false);
            }
            if is_skill_companion(path) {
                contents.insert(entry.absolute_path.clone(), OVERSIZED_FILE.to_string());
                return Ok(false);
            }
            return Err("Plugin file is too large".to_string());
        }
        if *fetched >= max_files {
            contents.insert(
                entry.absolute_path.clone(),
                if catalog_mode { UNFETCHED_FILE.to_string() } else { String::new() },
            );
            return Ok(false);
        }
        *fetched += 1;
        wanted.push(entry.absolute_path.clone());
        Ok(true)
    };

    for entry in entries.clone() {
        let path = entry.path.clone();
        if single_skill_mode && inside_nested(&path) {
            continue;
        }
        let standard = has_manifest && is_fetched_component(&path);
        let skill_document = (has_manifest
            && path.starts_with("skills/")
            && path.ends_with("/SKILL.md")
            && path.matches('/').count() == 2)
            || (!has_manifest
                && if single_skill_mode {
                    path == "SKILL.md"
                } else {
                    is_skill_document_path(&path)
                });
        if standard || skill_document {
            let limit = if catalog_mode { MAX_CATALOG_FILES } else { MAX_FILES };
            let added = add_wanted(&path, limit, &mut contents, &mut fetched, &mut wanted)?;
            if !added && !catalog_mode && entry.size.unwrap_or(0) <= file_byte_limit(&path) {
                return Err("Plugin directory has too many files".to_string());
            }
        }
    }

    download_files(
        reader,
        &repo,
        &sha,
        &prefix,
        catalog_mode,
        &wanted,
        &mut contents,
        &companion_blob_shas,
        &mut total,
    )
    .await?;

    if !skill_documents.is_empty() {
        let documents: HashSet<String> =
            skill_documents.iter().map(|s| s.path.clone()).collect();
        let mut resources: Vec<(String, Vec<String>)> = Vec::new();
        for skill in &skill_documents {
            let content = contents.get(&skill.absolute_path).cloned().unwrap_or_default();
            let Ok(parsed) = parse_skill_md(&content) else {
                continue;
            };
            let folder = skill_folder(&skill.path);
            let siblings: Vec<String> = entries
                .iter()
                .filter(|e| owned_by_skill(&e.path, &skill.path, &documents))
                .map(|e| {
                    if folder.is_empty() {
                        e.path.clone()
                    } else {
                        e.path[folder.len()..].to_string()
                    }
                })
                .collect();
            let referenced = referenced_skill_resources(&parsed.body, &siblings);
            if !referenced.is_empty() {
                resources.push((skill.path.clone(), referenced));
            }
        }
        resources.sort_by(|a, b| a.0.cmp(&b.0));
        let max_resource_files = if catalog_mode { MAX_CATALOG_FILES } else { MAX_FILES };
        let max_resource_bytes = if catalog_mode { MAX_CATALOG_BYTES } else { MAX_BYTES };
        let mut catalog_bytes = total;
        let mut scheduled: HashSet<String> = HashSet::new();
        let mut resource_wanted: Vec<String> = Vec::new();
        for (skill_path, paths) in &resources {
            let Some(skill) = skill_documents.iter().find(|s| &s.path == skill_path) else {
                continue;
            };
            let folder = skill_folder(&skill.path);
            let candidates: Vec<&TreeEntry> = paths
                .iter()
                .filter_map(|p| {
                    let key = if folder.is_empty() {
                        p.clone()
                    } else {
                        format!("{folder}{p}")
                    };
                    entry_by_path.get(&key).copied()
                })
                .filter(|entry| {
                    !scheduled.contains(&entry.absolute_path)
                        && contents.get(&entry.absolute_path).map(|c| c.as_str())
                            == Some(UNFETCHED_FILE)
                        && is_agent_skill_resource_path(if folder.is_empty() {
                            &entry.path
                        } else {
                            &entry.path[folder.len()..]
                        })
                })
                .collect();
            let fetchable: Vec<&TreeEntry> = candidates
                .iter()
                .copied()
                .filter(|e| e.size.unwrap_or(0) <= file_byte_limit(&e.path))
                .collect();
            let candidate_bytes: usize = fetchable.iter().map(|e| e.size.unwrap_or(0)).sum();
            if candidates.len() > MAX_AGENT_SKILL_FILES
                || candidate_bytes > MAX_AGENT_SKILL_FILES_BYTES
                || fetched + fetchable.len() > max_resource_files
                || catalog_bytes + candidate_bytes > max_resource_bytes
            {
                continue;
            }
            for entry in fetchable {
                fetched += 1;
                if let Some(s) = &entry.sha {
                    companion_blob_shas.insert(entry.absolute_path.clone(), s.clone());
                }
                if preview_only && entry.sha.is_some() && entry.size.is_some() {
                    contents.insert(entry.absolute_path.clone(), PREVIEW_COMPANION_FILE.to_string());
                } else {
                    resource_wanted.push(entry.absolute_path.clone());
                }
                scheduled.insert(entry.absolute_path.clone());
            }
            catalog_bytes += candidate_bytes;
        }
        if !resource_wanted.is_empty() {
            download_files(
                reader,
                &repo,
                &sha,
                &prefix,
                catalog_mode,
                &resource_wanted,
                &mut contents,
                &companion_blob_shas,
                &mut total,
            )
            .await?;
        }
    }

    let mut files: Vec<PluginRepoFile> = contents
        .into_iter()
        .map(|(path, content)| PluginRepoFile {
            blob_sha: companion_blob_shas.get(&path).cloned(),
            path,
            content,
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((files, sha))
}

#[allow(clippy::too_many_arguments)]
async fn download_files(
    reader: &dyn PluginTextReader,
    repo: &str,
    sha: &str,
    prefix: &str,
    catalog_mode: bool,
    paths: &[String],
    contents: &mut HashMap<String, String>,
    companion_blob_shas: &HashMap<String, String>,
    total: &mut usize,
) -> Result<(), String> {
    for abs in paths {
        let rel = &abs[prefix.len()..];
        let encoded = abs
            .split('/')
            .map(percent_encode_component)
            .collect::<Vec<_>>()
            .join("/");
        let body = reader
            .read(
                format!("https://raw.githubusercontent.com{repo}/{sha}/{encoded}"),
                file_byte_limit(rel),
            )
            .await?;
        if let Some(expected) = companion_blob_shas.get(abs)
            && is_full_sha(expected)
            && git_blob_sha1(&body) != *expected
        {
            return Err("Plugin companion file did not match the repository tree".to_string());
        }
        *total += body.len();
        if *total > if catalog_mode { MAX_CATALOG_BYTES } else { MAX_BYTES } {
            return Err("Plugin content is too large".to_string());
        }
        contents.insert(abs.clone(), body);
    }
    Ok(())
}

fn percent_encode_component(segment: &str) -> String {
    let mut out = String::new();
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Preview a plugin install from a source string (the TypeScript
/// `previewPluginInstall`).
pub async fn preview_plugin_install(
    reader: &dyn PluginTextReader,
    source: &str,
) -> Result<(ParsedPlugin, PluginSourceRef), String> {
    let source_ref = parse_plugin_source(source)?;
    let (mut files, resolved_sha) = fetch_github_repo(reader, &source_ref, true).await?;
    if let Some(r) = &source_ref.ref_
        && is_full_sha(r)
        && r != &resolved_sha
    {
        return Err("Plugin commit SHA did not match the requested pin".to_string());
    }
    if let Some(subdir) = &source_ref.subdir {
        let prefix = format!("{subdir}/");
        for f in &mut files {
            if let Some(stripped) = f.path.strip_prefix(&prefix) {
                f.path = stripped.to_string();
            }
        }
        files.retain(|f| !f.path.starts_with(&prefix) && f.path != *subdir);
        if files.is_empty() {
            return Err(format!("Plugin subdirectory \"{subdir}\" not found"));
        }
    }
    let repository_name = source_ref
        .git_url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let fallback_name = source_ref
        .subdir
        .as_ref()
        .and_then(|s| s.rsplit('/').next().map(str::to_string))
        .unwrap_or(repository_name);
    let parsed = parse_plugin_directory(&files, &resolved_sha, Some(&fallback_name))?;
    Ok((parsed, source_ref))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Completeness {
    Complete { has_connector: bool, skill_count: usize },
    Incomplete,
    /// Null means an MCP config is needed before servers can be classified.
    NeedsMcpConfig,
}

/// Classify manifest-backed plugin directories and manifestless Agent Skills
/// catalogs (the TypeScript `classifyPluginFiles`).
pub fn classify_plugin_files(
    paths: &[String],
    mcp_config: Option<&str>,
    sizes: &HashMap<String, usize>,
) -> Completeness {
    let has_manifest = paths.iter().any(|p| MANIFESTS.contains(&p.as_str()));
    let hidden_manifest = |p: &str| {
        p.starts_with('.')
            && p.ends_with("-plugin/plugin.json")
            && p.len() > 18
            && p[1..p.len() - 17].chars().all(|c| c != '/')
    };
    if !has_manifest && paths.iter().any(|p| hidden_manifest(p)) {
        return Completeness::Incomplete;
    }
    let skill_paths: Vec<&String> = paths.iter().filter(|p| is_skill_document_path(p)).collect();
    if !has_manifest && !skill_paths.is_empty() {
        let selected: Vec<&String> = if skill_paths.iter().any(|p| p.as_str() == "SKILL.md") {
            skill_paths.iter().copied().filter(|p| p.as_str() == "SKILL.md").collect()
        } else {
            skill_paths.clone()
        };
        let valid: Vec<&String> = selected
            .iter()
            .copied()
            .filter(|p| sizes.get(*p).copied().unwrap_or(0) <= MAX_FILE_BYTES)
            .collect();
        let valid_bytes: usize = valid.iter().map(|p| sizes.get(*p).copied().unwrap_or(0)).sum();
        if paths.len() > MAX_TREE_ENTRIES
            || selected.len() > MAX_CATALOG_SKILLS
            || valid.is_empty()
            || valid_bytes > MAX_CATALOG_BYTES
        {
            return Completeness::Incomplete;
        }
        return Completeness::Complete {
            has_connector: false,
            skill_count: valid.len(),
        };
    }
    let fetched: Vec<&String> = paths.iter().filter(|p| is_fetched_component(p)).collect();
    let fetched_bytes: usize = fetched.iter().map(|p| sizes.get(*p).copied().unwrap_or(0)).sum();
    if paths.len() > MAX_TREE_ENTRIES
        || fetched.len() > MAX_FILES
        || fetched_bytes > MAX_BYTES
    {
        return Completeness::Incomplete;
    }
    let mut skill_dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut skill_count = 0usize;
    for path in paths {
        if let Some(rest) = path.strip_prefix("skills/")
            && let Some((dir, file)) = rest.split_once('/')
            && !dir.is_empty()
            && !file.is_empty()
        {
            skill_dirs.entry(dir.to_string()).or_default().push(file.to_string());
        }
        if is_agent_file(path).is_some() || is_command_file(path).is_some() {
            skill_count += 1;
        }
    }
    for (dir, dir_files) in &skill_dirs {
        if !dir_files.iter().any(|f| f == "SKILL.md") {
            return Completeness::Incomplete;
        }
        let companions: Vec<&String> = dir_files.iter().filter(|f| f.as_str() != "SKILL.md").collect();
        if companions.len() > MAX_AGENT_SKILL_FILES
            || companions.iter().any(|f| !is_agent_skill_resource_path(f))
        {
            return Completeness::Incomplete;
        }
        let bytes: Vec<usize> = companions
            .iter()
            .map(|f| sizes.get(&format!("skills/{dir}/{f}")).copied().unwrap_or(0))
            .collect();
        if bytes.iter().any(|b| *b > MAX_SKILL_RESOURCE_BYTES)
            || bytes.iter().sum::<usize>() > MAX_AGENT_SKILL_FILES_BYTES
        {
            return Completeness::Incomplete;
        }
        skill_count += 1;
    }
    let mcp_path = paths.iter().find(|p| p.as_str() == "mcp.json" || p.as_str() == ".mcp.json");
    let mut servers = 0usize;
    if let Some(mcp_path) = mcp_path {
        let Some(config) = mcp_config else {
            return Completeness::NeedsMcpConfig;
        };
        let mut files_map: BTreeMap<String, String> = BTreeMap::new();
        files_map.insert(mcp_path.clone(), config.to_string());
        let mut skipped: Vec<PluginSkippedEntry> = Vec::new();
        servers = collect_mcp_servers(&files_map, None, &mut skipped).len();
        if !skipped.is_empty() {
            return Completeness::Incomplete;
        }
    }
    if servers == 0 && skill_count == 0 {
        return Completeness::Incomplete;
    }
    Completeness::Complete {
        has_connector: servers > 0,
        skill_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdMap;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const TREE_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

    #[test]
    fn source_parse_variants() {
        let p = parse_plugin_source("https://github.com/Owner/Repo.git@v1#sub/dir").unwrap();
        assert_eq!(p.git_url, "https://github.com/owner/repo");
        assert_eq!(p.ref_.as_deref(), Some("v1"));
        assert_eq!(p.subdir.as_deref(), Some("sub/dir"));

        let p = parse_plugin_source("https://github.com/o/r/tree/main/plugins/x").unwrap();
        assert_eq!(p.ref_.as_deref(), Some("main"));
        assert_eq!(p.subdir.as_deref(), Some("plugins/x"));

        assert_eq!(
            parse_plugin_source("http://github.com/o/r").unwrap_err(),
            "Plugin source must use HTTPS"
        );
        assert_eq!(
            parse_plugin_source("https://github.com/o").unwrap_err(),
            "Plugin source must identify an owner and repository"
        );
        assert_eq!(
            parse_plugin_source("https://user:pw@github.com/o/r").unwrap_err(),
            "Plugin source must not contain credentials"
        );
        assert_eq!(
            parse_plugin_source("https://github.com/o/r?x=1").unwrap_err(),
            "Plugin source must not contain a query or custom port"
        );
        assert!(parse_plugin_source("https://github.com/o/r#../evil").is_err());
    }

    #[test]
    fn skill_md_round_trip_and_errors() {
        let parsed = parse_skill_md(
            "---\nname: My Skill\ndescription: Does things: nicely\n---\nBody text\n",
        )
        .unwrap();
        assert_eq!(parsed.name, "My Skill");
        assert_eq!(parsed.description, "Does things: nicely");
        assert_eq!(parsed.body, "Body text\n");

        let built = build_skill_md("My Skill", "Does things: nicely", "Body\n").unwrap();
        assert!(built.starts_with("---\nname: My Skill\ndescription: \"Does things: nicely\"\n---\n"));
        let reparsed = parse_skill_md(&built).unwrap();
        assert_eq!(reparsed.description, "Does things: nicely");

        assert_eq!(
            parse_skill_md("no frontmatter").unwrap_err(),
            "SKILL.md must start with YAML frontmatter (--- ... ---)."
        );
        assert_eq!(
            parse_skill_md("---\nname: null\ndescription: x\n---\nB").unwrap().name,
            "null"
        );
    }

    fn file(path: &str, content: &str) -> PluginRepoFile {
        PluginRepoFile {
            path: path.to_string(),
            content: content.to_string(),
            blob_sha: None,
        }
    }

    #[test]
    fn manifest_plugin_with_skill_and_mcp() {
        let manifest = r#"{
          "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
          "name": "demo-plugin",
          "version": "1.2.0",
          "description": "A Grok Bot helper",
          "author": {"name": "Demo"},
          "keywords": ["demo"],
          "bogus": true
        }"#;
        let skill = "---\nname: Helper\ndescription: Helps out\n---\nDo the thing.\n";
        let mcp = r#"{"mcpServers": {
          "remote": {"type": "streamable-http", "url": "https://mcp.example.com/run", "headers": {"X-Key": "v"}},
          "local": {"command": "node", "args": ["x.js"]},
          "templated": {"url": "https://${HOST}/mcp"}
        }}"#;
        let parsed = parse_plugin_directory(
            &[
                file("plugin.json", manifest),
                file("skills/helper/SKILL.md", skill),
                file("mcp.json", mcp),
            ],
            SHA,
            None,
        )
        .unwrap();
        assert_eq!(parsed.format, "agent-plugins");
        assert_eq!(parsed.description, "A your bot helper");
        assert_eq!(parsed.skills.len(), 1);
        assert_eq!(parsed.mcp_servers.len(), 1);
        assert_eq!(parsed.mcp_servers[0].name, "remote");
        assert!(parsed
            .skipped
            .iter()
            .any(|s| s.kind == SkippedKind::UnsupportedField && s.name == "bogus"));
        assert!(parsed
            .skipped
            .iter()
            .any(|s| s.kind == SkippedKind::McpStdio && s.name == "local"));
        assert!(parsed
            .skipped
            .iter()
            .any(|s| s.kind == SkippedKind::McpInvalid && s.name == "templated"));
        assert!(installs_in_part(&parsed));
    }

    #[test]
    fn skills_bundle_without_manifest() {
        let skill = "---\nname: Solo\ndescription: Alone\n---\nBody\n";
        let parsed = parse_plugin_directory(
            &[file("lonely/SKILL.md", skill)],
            SHA,
            Some("fallback-name"),
        )
        .unwrap();
        assert_eq!(parsed.format, "agent-skills");
        assert_eq!(parsed.name, "fallback-name");
        assert_eq!(parsed.skills.len(), 1);
    }

    struct FakeReader {
        responses: StdMap<String, String>,
    }

    impl PluginTextReader for FakeReader {
        fn read<'a>(
            &'a self,
            url: String,
            _max_bytes: usize,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
            Box::pin(async move {
                self.responses
                    .get(&url)
                    .cloned()
                    .ok_or_else(|| format!("unexpected url {url}"))
            })
        }
    }

    #[tokio::test]
    async fn preview_fetches_and_parses() {
        let manifest = r#"{"$schema": "https://agent-plugins.org/schemas/1.1.0/plugin.schema.json", "name": "demo", "description": "Demo plugin"}"#;
        let mut responses = StdMap::new();
        responses.insert(
            "https://api.github.com/repos/owner/repo/commits?per_page=1".to_string(),
            format!(
                r#"[{{"sha": "{SHA}", "commit": {{"tree": {{"sha": "{TREE_SHA}"}}}}}}]"#
            ),
        );
        responses.insert(
            format!("https://api.github.com/repos/owner/repo/git/trees/{TREE_SHA}?recursive=1"),
            r#"{"tree": [
              {"path": "plugin.json", "type": "blob", "mode": "100644", "size": 10},
              {"path": "README.md", "type": "blob", "mode": "100644", "size": 5}
            ]}"#
            .to_string(),
        );
        responses.insert(
            format!("https://raw.githubusercontent.com/owner/repo/{SHA}/plugin.json"),
            manifest.to_string(),
        );
        let reader = FakeReader { responses };
        let (parsed, source_ref) = preview_plugin_install(
            &reader,
            "https://github.com/owner/repo",
        )
        .await
        .unwrap();
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.resolved_sha, SHA);
        assert_eq!(source_ref.git_url, "https://github.com/owner/repo");
    }

    #[test]
    fn classify_manifestless_and_manifest() {
        let sizes: StdMap<String, usize> = StdMap::new();
        let paths = vec!["a/SKILL.md".to_string(), "b/SKILL.md".to_string()];
        assert_eq!(
            classify_plugin_files(&paths, None, &sizes),
            Completeness::Complete { has_connector: false, skill_count: 2 }
        );
        let paths = vec!["plugin.json".to_string()];
        assert_eq!(classify_plugin_files(&paths, None, &sizes), Completeness::Incomplete);
        let paths = vec!["plugin.json".to_string(), "mcp.json".to_string()];
        assert_eq!(classify_plugin_files(&paths, None, &sizes), Completeness::NeedsMcpConfig);
    }
}
