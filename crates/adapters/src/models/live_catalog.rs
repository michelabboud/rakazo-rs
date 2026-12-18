//! Live API-key catalogs: trusted lists merged over the bundled catalog.
//!
//! TS source: `runtime/pi/models/pi-live-catalog.ts` (the pure merge and
//! the provider cache; the Prisma-backed space reads belong to MOD-5).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rakazo_contracts::models::ModelCatalogEntry;
use sha2::{Digest, Sha256};

use super::catalog::{Catalog, CatalogAuthKind};
use super::endpoint::EndpointPolicy;
use super::endpoint_transport::ModelHttp;
use super::live_cache::{live_model_catalog_enabled_from_env, CatalogFetch, LiveCatalogCache, LiveCatalogOptions};
use super::model_list::probe_catalog_provider_models;
use crate::safe_http::ResolveHostname;
use crate::types::AbortSignal;

/// Credential slots governing catalog availability for one space.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogSpaceAuth {
    pub by_provider: HashMap<String, CatalogAuthKind>,
    pub by_model: HashMap<String, HashMap<String, CatalogAuthKind>>,
    pub secret_id_by_provider: HashMap<String, String>,
    pub secret_id_by_model: HashMap<String, HashMap<String, String>>,
}

/// Whether a live list may replace bundled rows: at least a quarter
/// (rounded up) of the provider's bundled ids, and never empty.
pub fn trusted_provider_models(catalog: &Catalog, provider: &str, ids: &[String]) -> bool {
    let bundled: Vec<String> = catalog
        .entries(&super::allowlist::ProviderAllowlist::unrestricted())
        .into_iter()
        .filter(|entry| entry.provider == provider)
        .map(|entry| entry.id)
        .collect();
    let live: HashSet<&str> = ids.iter().map(String::as_str).collect();
    !live.is_empty()
        && bundled.iter().filter(|id| live.contains(id.as_str())).count()
            >= bundled.len().div_ceil(4)
}

/// Shared overlay: keep registry order, resolve candidates through
/// `resolve`, append additions within their provider (after its last
/// candidate), sorted by id with digit runs compared as numbers.
pub fn overlay_live_catalog(
    base: &[ModelCatalogEntry],
    candidates: &[ModelCatalogEntry],
    resolve: &dyn Fn(&ModelCatalogEntry) -> Option<ModelCatalogEntry>,
    additions: &[ModelCatalogEntry],
) -> Vec<ModelCatalogEntry> {
    let present: HashSet<*const ModelCatalogEntry> = base.iter().map(|entry| std::ptr::addr_of!(*entry)).collect();
    let mut last_index: HashMap<String, usize> = HashMap::new();
    for (index, entry) in candidates.iter().enumerate() {
        last_index.insert(entry.provider.clone(), index);
    }
    let mut out: Vec<ModelCatalogEntry> = Vec::new();
    for (index, entry) in candidates.iter().enumerate() {
        match resolve(entry) {
            Some(resolved) => out.push(resolved),
            None => {
                if present.contains(&std::ptr::addr_of!(*entry)) {
                    out.push(entry.clone());
                }
            }
        }
        if last_index.get(&entry.provider) == Some(&index) {
            let mut mine: Vec<&ModelCatalogEntry> = additions
                .iter()
                .filter(|addition| addition.provider == entry.provider)
                .collect();
            mine.sort_by(|a, b| natural_cmp(&a.id, &b.id));
            out.extend(mine.into_iter().cloned());
        }
    }
    out
}

/// Number-aware comparison: runs of digits compare as numbers.
pub fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut left_chars = left.chars().peekable();
    let mut right_chars = right.chars().peekable();
    loop {
        match (left_chars.peek(), right_chars.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(left_ch), Some(right_ch)) => {
                if left_ch.is_ascii_digit() && right_ch.is_ascii_digit() {
                    let left_num: String = left_chars.by_ref().take_while(|ch| ch.is_ascii_digit()).collect();
                    let right_num: String = right_chars.by_ref().take_while(|ch| ch.is_ascii_digit()).collect();
                    let left_val = left_num.trim_start_matches('0');
                    let right_val = right_num.trim_start_matches('0');
                    let ordering = left_val
                        .len()
                        .cmp(&right_val.len())
                        .then_with(|| left_val.cmp(right_val))
                        .then_with(|| left_num.len().cmp(&right_num.len()));
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                } else {
                    match left_ch.cmp(right_ch) {
                        Ordering::Equal => {
                            left_chars.next();
                            right_chars.next();
                        }
                        ordering => return ordering,
                    }
                }
            }
        }
    }
}

/// Merge trusted live lists over `base` for API-key providers (V7).
pub fn apply_provider_live_catalog(
    catalog: &Catalog,
    base: &[ModelCatalogEntry],
    auth: &CatalogSpaceAuth,
    live: &HashMap<String, Vec<String>>,
    selected: &HashSet<String>,
) -> Vec<ModelCatalogEntry> {
    let mut trusted_cache: HashMap<String, Option<HashSet<String>>> = HashMap::new();
    let effective = |provider: &str, id: &str,
                     trusted_cache: &mut HashMap<String, Option<HashSet<String>>>|
     -> Option<HashSet<String>> {
        let (kind, secret) = match auth.by_model.get(provider).and_then(|models| models.get(id)) {
            Some(override_kind) => (
                Some(*override_kind),
                auth.secret_id_by_model
                    .get(provider)
                    .and_then(|models| models.get(id))
                    .cloned(),
            ),
            None => (
                auth.by_provider.get(provider).copied(),
                auth.secret_id_by_provider.get(provider).cloned(),
            ),
        };
        if kind != Some(CatalogAuthKind::ApiKey) {
            return None;
        }
        let secret = secret?;
        let ids = live.get(&secret)?;
        let key = format!("{provider}:{secret}");
        if !trusted_cache.contains_key(&key) {
            let trusted = if trusted_provider_models(catalog, provider, ids) {
                Some(ids.iter().cloned().collect())
            } else {
                None
            };
            trusted_cache.insert(key.clone(), trusted);
        }
        trusted_cache.get(&key).cloned().flatten()
    };

    let mut additions: Vec<ModelCatalogEntry> = Vec::new();
    let providers: Vec<String> = {
        let mut seen: Vec<String> = Vec::new();
        for entry in base {
            if !seen.contains(&entry.provider) {
                seen.push(entry.provider.clone());
            }
        }
        seen
    };
    for provider in &providers {
        if catalog.probe_base_url(provider).is_none() {
            continue;
        }
        let mut ids: HashSet<String> = HashSet::new();
        if let Some(secret) = auth.secret_id_by_provider.get(provider)
            && let Some(list) = live.get(secret)
        {
            ids.extend(list.iter().cloned());
        }
        if let Some(models) = auth.by_model.get(provider) {
            for model_id in models.keys() {
                if let Some(secret) = auth
                    .secret_id_by_model
                    .get(provider)
                    .and_then(|secrets| secrets.get(model_id))
                    && let Some(list) = live.get(secret)
                {
                    ids.extend(list.iter().cloned());
                }
            }
        }
        for choice in selected {
            if let Some(rest) = choice.strip_prefix(&format!("{provider}:")) {
                ids.insert(rest.to_owned());
            }
        }
        for id in &ids {
            let trusted = effective(provider, id, &mut trusted_cache);
            if (trusted.as_ref().is_none_or(|trusted| !trusted.contains(id))
                && !selected.contains(&format!("{provider}:{id}")))
                || base.iter().any(|entry| &entry.provider == provider && &entry.id == id)
                || !super::catalog::is_chat_model_id(id)
            {
                continue;
            }
            if trusted.is_none() {
                continue;
            }
            if let Some(entry) = catalog.live_entry(provider, id, &Default::default()) {
                additions.push(entry);
            }
        }
    }

    let retained: Vec<ModelCatalogEntry> = base
        .iter()
        .filter(|entry| {
            if entry.catalog_probe != Some(true) {
                return true;
            }
            match effective(&entry.provider, &entry.id, &mut trusted_cache) {
                None => true,
                Some(ids) => {
                    ids.contains(&entry.id)
                        || selected.contains(&format!("{}:{}", entry.provider, entry.id))
                }
            }
        })
        .cloned()
        .collect();
    overlay_live_catalog(&retained, &retained, &|entry| Some(entry.clone()), &additions)
}

/// Cache identity version: SHA-256 hex of the stored ciphertext.
pub fn catalog_version(ciphertext: &str) -> String {
    let digest = Sha256::digest(ciphertext.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The provider live-list cache (V4).
pub struct ProviderCatalogCache {
    cache: LiveCatalogCache<String>,
    enabled_override: Option<bool>,
}

impl ProviderCatalogCache {
    pub fn new(enabled: Option<bool>) -> ProviderCatalogCache {
        ProviderCatalogCache {
            cache: LiveCatalogCache::new(LiveCatalogOptions::new(
                Duration::from_secs(6 * 60 * 60),
                Duration::from_secs(10 * 60),
                Duration::from_millis(1_500),
                Duration::from_secs(5),
                Duration::from_secs(24 * 60 * 60),
                256,
            )),
            enabled_override: enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        match self.enabled_override {
            Some(enabled) => enabled,
            None => live_model_catalog_enabled_from_env().unwrap_or(false),
        }
    }

    pub fn invalidate(&self, provider: &str) {
        self.cache.invalidate(&format!("{provider}:"));
    }

    /// Read the trusted list for one connection, probing when stale.
    #[allow(clippy::too_many_arguments)]
    /// `api_key` is the decrypted key for this attempt; without one the
    /// fetch is not attempted. The cache key carries a hash of the
    /// stored ciphertext (`version`), never the key.
    pub async fn read<R: ResolveHostname + Clone + 'static>(
        &self,
        http: &ModelHttp<R>,
        policy: &EndpointPolicy,
        catalog: &Catalog,
        provider: &str,
        secret_id: &str,
        version: &str,
        api_key: Option<String>,
        wait: Option<Duration>,
    ) -> Option<Vec<String>> {
        if !self.enabled() || catalog.probe_base_url(provider).is_none() {
            return None;
        }
        let http = http.clone();
        let policy = policy.clone();
        let catalog = catalog.clone();
        let provider = provider.to_owned();
        let cache_key = format!("{provider}:{secret_id}:{version}");
        let fetch: super::live_cache::CatalogFetchFn<String> =
            std::sync::Arc::new(move |signal: AbortSignal| {
                let http = http.clone();
                let policy = policy.clone();
                let catalog = catalog.clone();
                let provider = provider.clone();
                let api_key = api_key.clone();
                Box::pin(async move {
                    let Some(api_key) = api_key else {
                        return CatalogFetch::Attempted(None);
                    };
                    if signal.is_aborted() {
                        return CatalogFetch::Attempted(None);
                    }
                    match probe_catalog_provider_models(&http, &policy, &catalog, &provider, &api_key)
                        .await
                    {
                        Ok(ids) if trusted_provider_models(&catalog, &provider, &ids) => {
                            CatalogFetch::Attempted(Some(ids))
                        }
                        _ => CatalogFetch::Attempted(None),
                    }
                })
            });
        self.cache.read(&cache_key, fetch, wait).await
    }
}
