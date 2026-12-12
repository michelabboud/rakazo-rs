//! Plugin marketplace: public registry indexes are discovery hints, never
//! installation authority; the preview/digest gate validates and pins the
//! selected package. Ported from
//! `packages/adapters/src/integrations/plugin-marketplace.ts` and the
//! catalog helpers in `packages/core/src/integrations/plugin-catalog.ts`.
//!
//! Deviations, kept bounded: registry enrichment runs sequentially instead
//! of with bounded concurrency; an expired catalog refreshes inline instead
//! of serving stale while a background refresh runs; search word splitting
//! skips Unicode NFC normalization (no normalizer dependency).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::plugin_preview::{
    Completeness, PluginTextReader, classify_plugin_files, normalize_plugin_description,
    parse_plugin_source,
};

const MANIFEST_TTL: Duration = Duration::from_secs(60 * 60);
const CATALOG_TTL: Duration = Duration::from_secs(10 * 60);
const HOST_SPECIFIC_PLUGINS: [&str; 2] = ["cursor-sdk", "origin-apps"];
const FEATURED_UPSTREAM_SKILL_PACKS: [&str; 1] = ["teaching"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketplaceEntry {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub category: Option<String>,
    pub logo: Option<String>,
    pub homepage: Option<String>,
    pub domains: Vec<String>,
    pub registry: String,
    pub source: String,
    pub installed_source: String,
    pub has_connector: bool,
    pub skill_count: usize,
    pub featured: Option<bool>,
}

pub fn plugin_display_name(name: &str) -> String {
    name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const NAMED_CATEGORIES: [(&str, &[&str]); 10] = [
    (
        "productivity",
        &[
            "google-drive", "google-calendar", "google-docs", "google-sheets", "google-slides",
            "outlook-calendar", "onedrive", "sharepoint", "todoist", "calendly", "calcom",
            "smartsheet", "wrike", "coda", "guru", "craft", "mem", "readwise", "trello", "lark",
            "feishu", "zoom", "fireflies", "otter", "fathom", "circleback", "plaud", "docusign",
            "typeform", "jotform", "gamma", "quo",
        ],
    ),
    (
        "communication",
        &[
            "gmail", "outlook", "teams", "whatsapp-business", "ringcentral-phone",
            "ringcentral-chat", "intercom", "zoho-desk", "x", "stable",
        ],
    ),
    (
        "sales",
        &[
            "salesforce", "salesforce-headless-360", "hubspot", "gong", "clay", "outreach",
            "amplemarket", "attio", "hunter", "zoho-crm", "highlevel", "pitchbook",
            "shopify-store", "jobber",
        ],
    ),
    (
        "marketing",
        &[
            "google-ads", "klaviyo", "customer-io", "mailerlite", "brevo", "semrush", "ahrefs",
            "similarweb", "x-ads", "meta-ads", "tiktok-for-business", "buffer", "beehiiv",
            "meltwater", "profound", "helena", "omneky", "godaddy",
        ],
    ),
    (
        "finance",
        &[
            "stripe", "navan", "brex", "xero", "finance", "webull", "sp-global",
            "interactive-brokers", "daloopa", "robinhood", "coinbase", "etoro-trading",
            "x-money", "quickbooks-online", "zoho-books", "square", "finary",
        ],
    ),
    (
        "people",
        &["ashby", "greenhouse", "juicebox", "upwork", "workable", "workday", "gusto"],
    ),
    (
        "design",
        &["figma", "framer", "excalidraw", "canva", "videogen", "html-css-to-image"],
    ),
    ("code", &["github", "playwright"]),
    (
        "data",
        &[
            "google-cloud-bigquery", "power-bi", "databricks-genie-one", "posthog-mcp",
            "statsig",
        ],
    ),
    ("ops", &["vanta", "tailscale", "servicenow"]),
];

const REGISTRY_CATEGORIES: [(&str, &str); 12] = [
    ("productivity", "productivity"),
    ("development", "code"),
    ("developer-tools", "code"),
    ("deployment", "ops"),
    ("monitoring", "ops"),
    ("observability", "ops"),
    ("security", "ops"),
    ("database", "data"),
    ("media", "design"),
    ("design", "design"),
    ("marketing", "marketing"),
    ("finance", "finance"),
];

const RECOMMENDED: [&str; 16] = [
    "github", "stripe", "vercel", "figma", "hubspot", "salesforce", "sentry", "supabase",
    "calcom", "zoom", "datadog", "attio", "intercom", "cloudflare", "neon", "docusign",
];

pub fn plugin_category(name: &str, category: Option<&str>) -> Option<String> {
    for (cat, names) in NAMED_CATEGORIES {
        if names.contains(&name) {
            return Some(cat.to_string());
        }
    }
    if let Some(raw) = category {
        for (label, cat) in REGISTRY_CATEGORIES {
            if label == raw {
                return Some(cat.to_string());
            }
        }
    }
    None
}

fn recommended_rank(name: &str) -> usize {
    RECOMMENDED.iter().position(|n| *n == name).unwrap_or(RECOMMENDED.len())
}

fn quality_rank(entry: &MarketplaceEntry) -> usize {
    (if entry.logo.is_some() { 0 } else { 2 }) + (if entry.description.is_empty() { 1 } else { 0 })
}

pub fn compare_plugins(a: &MarketplaceEntry, b: &MarketplaceEntry) -> std::cmp::Ordering {
    let recommended = recommended_rank(&a.name).cmp(&recommended_rank(&b.name));
    if recommended != std::cmp::Ordering::Equal {
        return recommended;
    }
    let quality = quality_rank(a).cmp(&quality_rank(b));
    if quality != std::cmp::Ordering::Equal {
        return quality;
    }
    let by_name = a.display_name.cmp(&b.display_name);
    if by_name != std::cmp::Ordering::Equal {
        return by_name;
    }
    a.id.cmp(&b.id)
}

fn search_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Every query word starts a word of the text, or the text with its
/// separators removed.
pub fn matches_word_prefixes(text: &str, query: &str) -> bool {
    let wanted = search_words(query);
    let words = search_words(text);
    let compact = words.concat();
    wanted
        .iter()
        .all(|term| compact.starts_with(term.as_str()) || words.iter().any(|w| w.starts_with(term.as_str())))
}

pub fn plugin_search_text(entry: &MarketplaceEntry) -> String {
    let mut parts: Vec<&str> = vec![
        &entry.name,
        &entry.display_name,
        &entry.description,
        entry.category.as_deref().unwrap_or(""),
    ];
    parts.extend(entry.keywords.iter().map(String::as_str));
    parts.extend(entry.domains.iter().map(String::as_str));
    parts.join(" ")
}

pub fn matches_plugin_query(entry: &MarketplaceEntry, query: &str) -> bool {
    matches_word_prefixes(&plugin_search_text(entry), query)
}

/// Curated skill packs recommended by default in Skills.
pub fn curated_skill_packs() -> Vec<MarketplaceEntry> {
    vec![MarketplaceEntry {
        id: "rakazo:last30days".to_string(),
        name: "last30days".to_string(),
        display_name: "last30days".to_string(),
        description: "Research any topic across Reddit, X, YouTube, Hacker News, GitHub, and more from the last 30 days.".to_string(),
        keywords: [
            "research", "reddit", "youtube", "hacker news", "github", "trends", "last 30 days",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        category: Some("data".to_string()),
        logo: None,
        homepage: Some("https://github.com/mvanhorn/last30days-skill".to_string()),
        domains: Vec::new(),
        registry: "Rakazo".to_string(),
        source: "https://github.com/mvanhorn/last30days-skill@7b4eb89f74979945734c6c8601ef25f78e5ce476".to_string(),
        installed_source: "https://github.com/mvanhorn/last30days-skill".to_string(),
        has_connector: false,
        skill_count: 1,
        featured: None,
    }]
}

fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn catch_opt_str(value: Option<&serde_json::Value>, max: usize, min: usize) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = s.trim();
    if trimmed.chars().count() < min || trimmed.chars().count() > max {
        return None;
    }
    Some(trimmed.to_string())
}

/// Parses one registry marketplace index (the TypeScript
/// `parsePluginMarketplace` with its bounded entry schema).
pub fn parse_plugin_marketplace(
    raw: &str,
    registry_name: &str,
    registry_repository: &str,
) -> Result<(Vec<MarketplaceEntry>, usize), String> {
    let index: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| "Invalid marketplace index".to_string())?;
    let Some(plugins) = index.get("plugins").and_then(|v| v.as_array()) else {
        return Err("Invalid marketplace index".to_string());
    };
    if plugins.len() > 1000 {
        return Err("Invalid marketplace index".to_string());
    }
    let mut entries: Vec<MarketplaceEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut skipped = 0usize;
    for candidate in plugins {
        let Some(obj) = candidate.as_object() else {
            skipped += 1;
            continue;
        };
        // name: trimmed string 1..=120 (required)
        let name = match obj.get("name").and_then(|v| v.as_str()) {
            Some(n) if !n.trim().is_empty() && n.trim().chars().count() <= 120 => n.trim().to_string(),
            _ => {
                skipped += 1;
                continue;
            }
        };
        // description: optional string <= 4000
        let description = match obj.get("description") {
            None => None,
            Some(v) => match v.as_str() {
                Some(s) if s.chars().count() <= 4000 => Some(s.to_string()),
                _ => {
                    skipped += 1;
                    continue;
                }
            },
        };
        // keywords: optional array of <=120 strings, max 50
        let keywords: Vec<String> = match obj.get("keywords") {
            None => Vec::new(),
            Some(v) => match v.as_array() {
                Some(arr) if arr.len() <= 50 && arr.iter().all(|x| x.as_str().is_some_and(|s| s.chars().count() <= 120)) => {
                    arr.iter().map(|x| x.as_str().unwrap().to_string()).collect()
                }
                _ => {
                    skipped += 1;
                    continue;
                }
            },
        };
        let category = catch_opt_str(obj.get("category"), 60, 1).map(|c| c.to_lowercase());
        let homepage = obj
            .get("homepage")
            .and_then(|v| v.as_str())
            .filter(|s| s.chars().count() <= 2048 && reqwest::Url::parse(s).is_ok())
            .map(str::to_string);
        let domains: Vec<String> = match obj.get("domains") {
            Some(v) => match v.as_array() {
                Some(arr) if arr.len() <= 20 && arr.iter().all(|x| x.as_str().is_some_and(|s| s.chars().count() <= 253)) => {
                    arr.iter().map(|x| x.as_str().unwrap().to_string()).collect()
                }
                _ => Vec::new(), // zod .catch(undefined)
            },
            None => Vec::new(),
        };
        if HOST_SPECIFIC_PLUGINS.contains(&name.to_lowercase().as_str()) {
            skipped += 1;
            continue;
        }
        // source union
        enum Source {
            Text(String),
            Url { url: String, sha: String, path: Option<String> },
            Local { path: String },
        }
        let source: Source = match obj.get("source") {
            Some(serde_json::Value::String(s)) if s.chars().count() <= 2048 => Source::Text(s.clone()),
            Some(v @ serde_json::Value::Object(_)) => {
                let o = v.as_object().unwrap();
                if o.get("source").and_then(|x| x.as_str()) == Some("url") {
                    let url = o.get("url").and_then(|x| x.as_str()).filter(|s| s.chars().count() <= 2048);
                    let sha = o.get("sha").and_then(|x| x.as_str()).filter(|s| is_full_sha(s));
                    let path = o.get("path").and_then(|x| x.as_str()).filter(|s| s.chars().count() <= 2048).map(str::to_string);
                    match (url, sha) {
                        (Some(u), Some(s)) => Source::Url { url: u.to_string(), sha: s.to_string(), path },
                        _ => {
                            skipped += 1;
                            continue;
                        }
                    }
                } else if o.get("type").and_then(|x| x.as_str()) == Some("local") {
                    match o.get("path").and_then(|x| x.as_str()).filter(|s| s.starts_with("./") && s.chars().count() <= 2048) {
                        Some(p) => Source::Local { path: p.to_string() },
                        None => {
                            skipped += 1;
                            continue;
                        }
                    }
                } else {
                    skipped += 1;
                    continue;
                }
            }
            _ => {
                skipped += 1;
                continue;
            }
        };
        let from = match &source {
            Source::Text(s) => {
                if s.starts_with("https://") {
                    s.clone()
                } else {
                    format!("{registry_repository}#{}", s.strip_prefix("./").unwrap_or(s))
                }
            }
            Source::Local { path } => {
                format!("{registry_repository}#{}", &path[2..])
            }
            Source::Url { url, path, .. } => match path {
                Some(p) => format!("{url}#{}", p.strip_prefix("./").unwrap_or(p.strip_prefix('.').unwrap_or(p))),
                None => url.clone(),
            },
        };
        let parsed = match parse_plugin_source(&from) {
            Ok(p) => p,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let host_ok = reqwest::Url::parse(&parsed.git_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"));
        if !host_ok {
            skipped += 1;
            continue;
        }
        let pin: Option<String> = match &source {
            Source::Url { sha, .. } => {
                if let Some(r) = &parsed.ref_
                    && r != sha
                {
                    skipped += 1;
                    continue;
                }
                Some(sha.clone())
            }
            _ => parsed.ref_.clone(),
        };
        let suffix = parsed
            .subdir
            .as_ref()
            .map(|s| format!("#{s}"))
            .unwrap_or_default();
        let installed_source = format!("{}{}", parsed.git_url, suffix);
        let install_source = match &pin {
            Some(p) => format!("{}@{}{}", parsed.git_url, p, suffix),
            None => installed_source.clone(),
        };
        if seen.contains(&install_source) {
            skipped += 1;
            continue;
        }
        seen.insert(install_source.clone());
        entries.push(MarketplaceEntry {
            id: format!("{registry_name}:{install_source}"),
            name: name.clone(),
            display_name: plugin_display_name(&name),
            description: normalize_plugin_description(description.as_deref().unwrap_or("")),
            keywords,
            category,
            logo: None,
            homepage,
            domains,
            registry: registry_name.to_string(),
            source: install_source,
            installed_source,
            has_connector: false,
            skill_count: 0,
            featured: None,
        });
    }
    Ok((entries, skipped))
}

#[derive(Clone)]
struct Registry {
    name: &'static str,
    repository: &'static str,
    path: &'static str,
    manifest: &'static str,
    component_index: Option<&'static str>,
}

const REGISTRIES: [Registry; 2] = [
    Registry {
        name: "Cursor",
        repository: "https://github.com/cursor/plugins",
        path: ".cursor-plugin/marketplace.json",
        manifest: ".cursor-plugin/plugin.json",
        component_index: None,
    },
    Registry {
        name: "xAI",
        repository: "https://github.com/xai-org/plugin-marketplace",
        path: ".grok-plugin/marketplace.json",
        manifest: ".grok-plugin/plugin.json",
        component_index: Some(".grok-plugin/plugin-index.json"),
    },
];

#[derive(Clone)]
struct RegistryData {
    entries: Vec<MarketplaceEntry>,
    skipped: usize,
}

type RepoTree = (Vec<String>, HashMap<String, usize>);

#[derive(Default)]
struct ManifestInfo {
    display_name: Option<String>,
    category: Option<String>,
    logo: Option<String>,
}

fn valid_logo_path(logo: &str) -> bool {
    let lower = logo.to_lowercase();
    !logo.starts_with('/')
        && !logo.contains("..")
        && logo.chars().count() <= 512
        && logo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
        && [".svg", ".png", ".jpg", ".jpeg", ".webp"].iter().any(|ext| lower.ends_with(ext))
}

fn parse_manifest_info(text: &str) -> Option<ManifestInfo> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let bounded = |key: &str, max: usize| -> Option<String> {
        let s = obj.get(key)?.as_str()?;
        let trimmed = s.trim();
        (!trimmed.is_empty() && trimmed.chars().count() <= max).then(|| trimmed.to_string())
    };
    let logo = obj
        .get("logo")
        .and_then(|v| v.as_str())
        .filter(|s| valid_logo_path(s))
        .map(str::to_string);
    Some(ManifestInfo {
        display_name: bounded("displayName", 120),
        category: bounded("category", 60),
        logo,
    })
}

/// Hosted MCP servers and skill-like parts install; anything else in the
/// index does not.
fn classify_indexed(
    components: &BTreeMap<String, Vec<Option<String>>>,
) -> Option<Completeness> {
    let mut skill_count = 0usize;
    let mut connectors = 0usize;
    for (kind, parts) in components {
        if ["skills", "agents", "commands"].contains(&kind.as_str()) {
            skill_count += parts.len();
        } else if kind == "mcpServers"
            && parts.iter().all(|p| p.as_deref() == Some("http"))
        {
            connectors += parts.len();
        } else if !parts.is_empty() {
            return None;
        }
    }
    if connectors > 0 || skill_count > 0 {
        Some(Completeness::Complete {
            has_connector: connectors > 0,
            skill_count,
        })
    } else {
        None
    }
}

/// Cache is per service instance; failures are never cached (except a
/// confirmed HTTP 404 manifest, which caches as missing for the TTL).
pub struct PluginMarketplaceService {
    reader: Arc<dyn PluginTextReader>,
    cache: Mutex<HashMap<String, (RegistryData, Instant)>>,
    files: Mutex<HashMap<String, (Option<String>, Instant)>>,
    trees: Mutex<HashMap<String, (RepoTree, Instant)>>,
    unreadable: Mutex<HashMap<String, Instant>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl PluginMarketplaceService {
    pub fn new(reader: Arc<dyn PluginTextReader>) -> Self {
        Self {
            reader,
            cache: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            trees: Mutex::new(HashMap::new()),
            unreadable: Mutex::new(HashMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn mark_unreadable(&self, source: &str) {
        self.unreadable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.to_string(), Instant::now() + MANIFEST_TTL);
    }

    pub fn clear_unreadable(&self, source: &str) {
        self.unreadable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(source);
    }

    pub fn is_unreadable(&self, source: &str) -> bool {
        self.unreadable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Starts loading every registry (the TypeScript `warm`).
    pub async fn warm(&self) -> Result<(), String> {
        for registry in &REGISTRIES {
            self.registry_data(registry).await?;
        }
        Ok(())
    }

    pub async fn catalog(&self, query: &str) -> (Vec<MarketplaceEntry>, Vec<String>, usize) {
        let mut entries: Vec<MarketplaceEntry> = Vec::new();
        let mut unavailable: Vec<String> = Vec::new();
        let mut skipped_entries = 0usize;
        for registry in &REGISTRIES {
            match self.registry_data(registry).await {
                Ok(data) => {
                    entries.extend(data.entries);
                    skipped_entries += data.skipped;
                }
                Err(_) => unavailable.push(registry.name.to_string()),
            }
        }
        let now = Instant::now();
        let unreadable = self.unreadable.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<MarketplaceEntry> = entries
            .into_iter()
            .filter(|entry| unreadable.get(&entry.source).is_none_or(|until| *until <= now))
            .map(|mut entry| {
                entry.category = plugin_category(&entry.name, entry.category.as_deref());
                entry
            })
            .filter(|entry| matches_plugin_query(entry, query))
            .collect();
        out.sort_by(compare_plugins);
        (out, unavailable, skipped_entries)
    }

    async fn registry_data(&self, registry: &Registry) -> Result<RegistryData, String> {
        if let Some((data, expires)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(registry.name)
            && *expires > Instant::now()
        {
            return Ok(data.clone());
        }
        let _guard = self.refresh_lock.lock().await;
        if let Some((data, expires)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(registry.name)
            && *expires > Instant::now()
        {
            return Ok(data.clone());
        }
        let data = self.refresh(registry).await?;
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(registry.name.to_string(), (data.clone(), Instant::now() + CATALOG_TTL));
        Ok(data)
    }

    async fn refresh(&self, registry: &Registry) -> Result<RegistryData, String> {
        let repo_path = reqwest::Url::parse(registry.repository)
            .map(|u| u.path().to_string())
            .unwrap_or_default();
        let text = self
            .reader
            .read(
                format!("https://raw.githubusercontent.com{repo_path}/HEAD/{}", registry.path),
                2_000_000,
            )
            .await?;
        if text.len() > 2_000_000 {
            return Err("Marketplace index is too large".to_string());
        }
        let (parsed_entries, parsed_skipped) =
            parse_plugin_marketplace(&text, registry.name, registry.repository)?;
        let before_len = parsed_entries.len();
        let entries = self.with_details(registry, &repo_path, parsed_entries).await?;
        Ok(RegistryData {
            skipped: parsed_skipped + (before_len - entries.len()),
            entries,
        })
    }

    async fn cached_text(&self, url: &str, max_bytes: usize) -> Option<String> {
        if let Some((text, expires)) = self.files.lock().unwrap_or_else(|e| e.into_inner()).get(url)
            && *expires > Instant::now()
        {
            return text.clone();
        }
        match self.reader.read(url.to_string(), max_bytes).await {
            Ok(text) => {
                self.files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(url.to_string(), (Some(text.clone()), Instant::now() + MANIFEST_TTL));
                Some(text)
            }
            Err(error) => {
                // Only a confirmed missing file is an answer.
                if error.contains("404") {
                    self.files
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(url.to_string(), (None, Instant::now() + MANIFEST_TTL));
                }
                None
            }
        }
    }

    async fn repo_tree(
        &self,
        registry: &Registry,
        repo_path: &str,
    ) -> Result<(Vec<String>, HashMap<String, usize>), String> {
        if let Some((listing, expires)) =
            self.trees.lock().unwrap_or_else(|e| e.into_inner()).get(registry.name)
            && *expires > Instant::now()
        {
            return Ok(listing.clone());
        }
        let text = self
            .reader
            .read(
                format!("https://api.github.com/repos{repo_path}/git/trees/HEAD?recursive=1"),
                8_000_000,
            )
            .await?;
        let tree: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if tree.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false)
            || !tree.get("tree").is_some_and(|v| v.is_array())
        {
            return Err("Registry tree is incomplete".to_string());
        }
        let mut paths: Vec<String> = Vec::new();
        let mut sizes: HashMap<String, usize> = HashMap::new();
        for entry in tree["tree"].as_array().unwrap() {
            if entry.get("type").and_then(|v| v.as_str()) != Some("blob") {
                continue;
            }
            if let Some(path) = entry.get("path").and_then(|v| v.as_str()) {
                paths.push(path.to_string());
                sizes.insert(
                    path.to_string(),
                    entry.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                );
            }
        }
        let listing = (paths, sizes);
        self.trees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(registry.name.to_string(), (listing.clone(), Instant::now() + MANIFEST_TTL));
        Ok(listing)
    }

    async fn with_details(
        &self,
        registry: &Registry,
        repo_path: &str,
        entries: Vec<MarketplaceEntry>,
    ) -> Result<Vec<MarketplaceEntry>, String> {
        let raw = format!("https://raw.githubusercontent.com{repo_path}/HEAD/");
        let prefix = format!("{}#", registry.repository);
        let (tree_listing, component_index) =
            if let Some(index_path) = registry.component_index {
                let text = self.reader.read(format!("{raw}{index_path}"), 2_000_000).await?;
                let parsed: serde_json::Value =
                    serde_json::from_str(&text).map_err(|e| e.to_string())?;
                let plugins = parsed
                    .get("plugins")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                (None, Some(plugins))
            } else {
                (Some(self.repo_tree(registry, repo_path).await?), None)
            };
        let mut out: Vec<MarketplaceEntry> = Vec::new();
        for entry in &entries {
            let dir: Option<String> = entry
                .installed_source
                .strip_prefix(&prefix)
                .map(str::to_string);
            let manifest_text = match &dir {
                Some(d) => {
                    self.cached_text(&format!("{raw}{d}/{}", registry.manifest), 64_000)
                        .await
                }
                None => None,
            };
            let manifest = manifest_text.as_deref().and_then(parse_manifest_info);
            let parts: Option<Completeness> = if let Some(index) = &component_index {
                let indexed = index.get(&entry.name);
                let pin = find_sha_pin(&entry.source);
                match indexed {
                    Some(components_entry) => {
                        let indexed_sha = components_entry
                            .get("sha")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        if pin.is_none() || indexed_sha.as_deref() == pin.as_deref() {
                            let components = parse_index_components(components_entry);
                            classify_indexed(&components)
                        } else {
                            None
                        }
                    }
                    None => None,
                }
            } else if let Some(d) = &dir {
                let (paths, sizes) = tree_listing.as_ref().unwrap();
                let own: Vec<String> = paths
                    .iter()
                    .filter(|p| p.starts_with(&format!("{d}/")))
                    .map(|p| p[d.len() + 1..].to_string())
                    .collect();
                let mcp_path = own
                    .iter()
                    .find(|p| p.as_str() == "mcp.json" || p.as_str() == ".mcp.json")
                    .cloned();
                let mcp_text = match &mcp_path {
                    Some(mp) => {
                        self.cached_text(&format!("{raw}{d}/{mp}"), 256_000).await
                    }
                    None => None,
                };
                let own_sizes: HashMap<String, usize> = own
                    .iter()
                    .map(|p| (p.clone(), sizes.get(&format!("{d}/{p}")).copied().unwrap_or(0)))
                    .collect();
                match classify_plugin_files(&own, mcp_text.as_deref(), &own_sizes) {
                    Completeness::Incomplete | Completeness::NeedsMcpConfig => None,
                    done @ Completeness::Complete { .. } => Some(done),
                }
            } else {
                None
            };
            let Some(parts) = parts else {
                continue;
            };
            let Completeness::Complete { has_connector, skill_count } = parts else {
                continue;
            };
            let mut enriched = entry.clone();
            enriched.has_connector = has_connector;
            enriched.skill_count = skill_count;
            if let Some(m) = &manifest {
                if let Some(dn) = &m.display_name {
                    enriched.display_name = dn.clone();
                }
                if enriched.category.is_none()
                    && let Some(cat) = &m.category
                {
                    enriched.category = Some(cat.to_lowercase());
                }
                if let (Some(logo), Some(d)) = (&m.logo, &dir) {
                    enriched.logo = Some(format!(
                        "{raw}{d}/{}",
                        logo.strip_prefix("./").unwrap_or(logo)
                    ));
                }
            }
            if !has_connector && !FEATURED_UPSTREAM_SKILL_PACKS.contains(&entry.name.to_lowercase().as_str()) {
                enriched.featured = Some(false);
            }
            out.push(enriched);
        }
        Ok(out)
    }
}

fn find_sha_pin(source: &str) -> Option<String> {
    // /@([a-f0-9]{40})/
    let bytes = source.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'@' {
            let candidate = &source[i + 1..];
            if candidate.len() >= 40
                && candidate[..40]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Some(candidate[..40].to_string());
            }
        }
        i += 1;
    }
    None
}

fn parse_index_components(
    entry: &serde_json::Value,
) -> BTreeMap<String, Vec<Option<String>>> {
    let mut out: BTreeMap<String, Vec<Option<String>>> = BTreeMap::new();
    if let Some(components) = entry.get("components").and_then(|v| v.as_object()) {
        for (kind, parts) in components {
            let descriptions: Vec<Option<String>> = parts
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|p| {
                            p.get("description")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.insert(kind.clone(), descriptions);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdMap;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    struct FakeReader {
        responses: StdMap<String, String>,
    }

    impl PluginTextReader for FakeReader {
        fn read<'a>(
            &'a self,
            url: String,
            _max_bytes: usize,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
            Box::pin(std::future::poll_fn(move |_cx: &mut Context<'_>| {
                Poll::Ready(
                    self.responses
                        .get(&url)
                        .cloned()
                        .ok_or_else(|| "HTTP 404".to_string()),
                )
            }))
        }
    }

    #[test]
    fn parse_marketplace_entries_and_skips() {
        let raw = r#"{"plugins": [
          {"name": "demo-tool", "description": "A Grok Bot tool", "source": "./plugins/demo", "category": "Development"},
          {"name": "cursor-sdk", "source": "https://github.com/x/y"},
          {"name": "pinned", "source": {"source": "url", "url": "https://github.com/o/r", "sha": "0123456789abcdef0123456789abcdef01234567", "path": "pack"}},
          {"name": "", "source": "https://github.com/o/r"}
        ]}"#;
        let (entries, skipped) = parse_plugin_marketplace(raw, "Cursor", "https://github.com/cursor/plugins").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(skipped, 2);
        assert_eq!(entries[0].installed_source, "https://github.com/cursor/plugins#plugins/demo");
        assert_eq!(entries[0].description, "A your bot tool");
        assert_eq!(entries[0].display_name, "Demo Tool");
        assert_eq!(entries[1].source, "https://github.com/o/r@0123456789abcdef0123456789abcdef01234567#pack");
    }

    #[test]
    fn category_compare_and_query() {
        assert_eq!(plugin_category("github", None).as_deref(), Some("code"));
        assert_eq!(plugin_category("mystery", Some("database")).as_deref(), Some("data"));
        assert_eq!(plugin_category("mystery", None), None);

        let mut a = curated_skill_packs()[0].clone();
        let mut b = a.clone();
        b.name = "github".to_string();
        b.display_name = "GitHub".to_string();
        b.id = "Cursor:github".to_string();
        assert_eq!(compare_plugins(&b, &a), std::cmp::Ordering::Less);

        a.name = "last30days".to_string();
        assert!(matches_plugin_query(&a, "reddit"));
        assert!(matches_plugin_query(&a, "last 30"));
        assert!(!matches_plugin_query(&a, "kubernetes"));
    }

    #[tokio::test]
    async fn catalog_enriches_vendored_cursor_plugin() {
        let mut responses: StdMap<String, String> = StdMap::new();
        responses.insert(
            "https://raw.githubusercontent.com/cursor/plugins/HEAD/.cursor-plugin/marketplace.json".to_string(),
            r#"{"plugins": [{"name": "demo", "source": "./demo"}]}"#.to_string(),
        );
        responses.insert(
            "https://api.github.com/repos/cursor/plugins/git/trees/HEAD?recursive=1".to_string(),
            r#"{"tree": [
              {"path": "demo/.cursor-plugin/plugin.json", "type": "blob", "size": 10},
              {"path": "demo/skills/helper/SKILL.md", "type": "blob", "size": 10}
            ]}"#.to_string(),
        );
        responses.insert(
            "https://raw.githubusercontent.com/cursor/plugins/HEAD/demo/.cursor-plugin/plugin.json".to_string(),
            r#"{"displayName": "Demo Pro", "category": "Finance", "logo": "logo.svg"}"#.to_string(),
        );
        let service = PluginMarketplaceService::new(Arc::new(FakeReader { responses }));
        let (entries, unavailable, _skipped) = service.catalog("").await;
        // xAI is unavailable in this fake (404); Cursor resolves.
        assert_eq!(unavailable, vec!["xAI".to_string()]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].display_name, "Demo Pro");
        assert_eq!(entries[0].category.as_deref(), Some("finance"));
        assert_eq!(entries[0].skill_count, 1);
        assert_eq!(entries[0].featured, Some(false));
        assert!(entries[0].logo.as_deref().unwrap().ends_with("/demo/logo.svg"));

        service.mark_unreadable(&entries[0].source.clone());
        let (entries2, _, _) = service.catalog("").await;
        assert!(entries2.is_empty());
        service.clear_unreadable(&entries[0].source.clone());
        let (entries3, _, _) = service.catalog("").await;
        assert_eq!(entries3.len(), 1);
    }
}
