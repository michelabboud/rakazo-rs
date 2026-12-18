//! MOD-1 acceptance: the bundled model catalog (C1-C31).

#![allow(clippy::too_many_lines)]

use std::collections::{BTreeMap, HashMap, HashSet};

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::card::{
    calculate_cost, clamp_thinking_level, maximum_call_cost, supported_thinking_levels,
    InputKind, ModelApi, ModelCard, ModelCost, ModelCostTier, TokenCounts,
};
use rakazo_adapters::models::catalog::{
    catalog_model_label, Catalog, CatalogAuthKind, CatalogEnv,
};
use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::{ModelSettings, DEFAULT_MODEL_CONTEXT_WINDOW};

fn empty_env() -> CatalogEnv {
    CatalogEnv::default()
}

fn load(env: &CatalogEnv) -> Catalog {
    Catalog::load(env).expect("catalog loads")
}

fn hand_card(reasoning: bool, map: BTreeMap<String, Option<String>>) -> ModelCard {
    ModelCard {
        id: "hand/model".to_owned(),
        name: "Hand Model".to_owned(),
        api: ModelApi::OpenAiResponses,
        provider: "hand".to_owned(),
        base_url: "https://hand.example/v1".to_owned(),
        reasoning,
        input: vec![InputKind::Text],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 8_192,
        thinking_level_map: map,
        compat: serde_json::Map::new(),
        headers: BTreeMap::new(),
        prompt_cache: None,
        input_limits: None,
    }
}

/// 1. With an empty environment `entries` equals the golden listing.
#[test]
fn golden_catalog_matches() {
    let catalog = load(&empty_env());
    let entries = catalog.entries(&ProviderAllowlist::unrestricted());
    let golden_text = include_str!("fixtures/catalog.golden.json");
    let golden: Vec<serde_json::Value> =
        serde_json::from_str(golden_text).expect("golden parses");
    let actual: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| serde_json::to_value(entry).expect("entry serializes"))
        .collect();
    assert_eq!(actual.len(), golden.len(), "entry count");
    for (index, (got, want)) in actual.iter().zip(golden.iter()).enumerate() {
        if got != want {
            let got_obj = got.as_object().expect("object");
            let want_obj = want.as_object().expect("object");
            let mut keys: Vec<&String> = got_obj.keys().chain(want_obj.keys()).collect();
            keys.sort();
            keys.dedup();
            let diffs: Vec<String> = keys
                .iter()
                .filter(|key| got_obj.get(key.as_str()) != want_obj.get(key.as_str()))
                .map(|key| {
                    format!(
                        "{}: got {:?} want {:?}",
                        key,
                        got_obj.get(*key),
                        want_obj.get(*key)
                    )
                })
                .collect();
            panic!(
                "entry {index} ({}:{}) differs:\n{}",
                want["provider"], want["id"],
                diffs.join("\n")
            );
        }
    }
}

/// 2. Level rules (C5, C6).
#[test]
fn thinking_level_rules() {
    let mut map = BTreeMap::new();
    map.insert("off".to_owned(), None);
    map.insert("xhigh".to_owned(), Some("xhigh".to_owned()));
    let card = hand_card(true, map);
    let levels: Vec<&str> = supported_thinking_levels(&card)
        .iter()
        .map(|level| match level {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        })
        .collect();
    assert_eq!(levels, ["minimal", "low", "medium", "high", "xhigh"]);
    assert_eq!(clamp_thinking_level(&card, "off"), ThinkingLevel::Minimal);
    assert_eq!(clamp_thinking_level(&card, "max"), ThinkingLevel::Xhigh);
    assert_eq!(clamp_thinking_level(&card, "banana"), ThinkingLevel::Minimal);

    let plain = hand_card(false, BTreeMap::new());
    assert_eq!(supported_thinking_levels(&plain), [ThinkingLevel::Off]);
    assert_eq!(clamp_thinking_level(&plain, "high"), ThinkingLevel::Off);
}

/// 3. Price tiers and one-hour cache writes (C7).
#[test]
fn tier_pricing() {
    let cost = ModelCost {
        input: 3.0,
        output: 15.0,
        cache_read: 0.3,
        cache_write: 3.75,
        image_output: None,
        tiers: vec![ModelCostTier {
            input_tokens_above: 272_000,
            input: 6.0,
            output: 22.5,
            cache_read: 0.6,
            cache_write: 7.5,
        }],
    };
    let at_base = calculate_cost(
        &cost,
        &TokenCounts {
            input: 272_000,
            ..TokenCounts::default()
        },
    );
    assert!((at_base.input - 272_000.0 * 3.0 / 1_000_000.0).abs() < 1e-12);
    let at_tier = calculate_cost(
        &cost,
        &TokenCounts {
            input: 272_001,
            ..TokenCounts::default()
        },
    );
    assert!((at_tier.input - 272_001.0 * 6.0 / 1_000_000.0).abs() < 1e-12);

    // One-hour writes are in the tier's token sum too, so price them on
    // a tier-free cost: 1M writes at 2 x input rate 3.0 costs 6.0.
    let flat = ModelCost {
        input: 3.0,
        output: 15.0,
        cache_read: 0.3,
        cache_write: 3.75,
        image_output: None,
        tiers: Vec::new(),
    };
    let one_hour = calculate_cost(
        &flat,
        &TokenCounts {
            cache_write: 1_000_000,
            cache_write_1h: 1_000_000,
            ..TokenCounts::default()
        },
    );
    assert!((one_hour.cache_write - 6.0).abs() < 1e-12);
}

/// 4. Highest possible price (C8).
#[test]
fn maximum_price_rules() {
    let zeros = ModelCost::default();
    assert_eq!(maximum_call_cost(&zeros, 100, 100, false), None);

    let negative = ModelCost {
        input: -1.0,
        output: 1.0,
        ..ModelCost::default()
    };
    assert_eq!(maximum_call_cost(&negative, 100, 100, false), None);

    let mut cost = ModelCost {
        input: 1.0,
        output: 2.0,
        cache_read: 0.0,
        cache_write: 0.0,
        image_output: None,
        tiers: vec![
            ModelCostTier {
                input_tokens_above: 100_000,
                input: 5.0,
                output: 1.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            ModelCostTier {
                input_tokens_above: 200_000,
                input: 2.0,
                output: 9.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
        ],
    };
    let _ = &mut cost;
    let highest = maximum_call_cost(&cost, 1_000_000, 1_000_000, false)
        .expect("a price exists");
    // Highest input rate 5 (first tier), highest output rate 9 (second).
    assert!((highest - 14.0).abs() < 1e-12);
}

/// 5. Hidden models and saved choices (C9, C10).
#[test]
fn hidden_and_offered() {
    let catalog = load(&empty_env());
    let entries = catalog.entries(&ProviderAllowlist::unrestricted());

    let zero_opencode = entries
        .iter()
        .filter(|entry| entry.provider == "opencode")
        .find(|entry| {
            catalog
                .card("opencode", &entry.id)
                .is_some_and(|card| card.cost.input == 0.0 && card.cost.output == 0.0)
        })
        .expect("bundled data has a zero-price opencode model");
    assert!(catalog.hidden("opencode", &zero_opencode.id));

    let priced_opencode = entries
        .iter()
        .filter(|entry| entry.provider == "opencode")
        .find(|entry| {
            catalog
                .card("opencode", &entry.id)
                .is_some_and(|card| card.cost.input > 0.0 || card.cost.output > 0.0)
        })
        .expect("bundled data has a priced opencode model");
    assert!(!catalog.hidden("opencode", &priced_opencode.id));

    assert!(catalog.hidden("openrouter", "some/model:batch"));

    // The registry rule hides the groq id even though pi 1.7.0 no longer
    // bundles it; google's unserved 2.5 ids are bundled and exercise the
    // same offered/saved path on real entries.
    assert!(catalog.hidden("groq", "llama-3.1-8b-instant"));
    assert!(catalog.hidden("google", "gemini-2.5-flash"));
    let offered = catalog.offered(&entries, &HashSet::new());
    assert!(
        !offered
            .iter()
            .any(|entry| entry.provider == "google" && entry.id == "gemini-2.5-flash"),
        "unserved model is not offered"
    );
    let saved: HashSet<String> = ["google:gemini-2.5-flash".to_owned()].into_iter().collect();
    let offered_saved = catalog.offered(&entries, &saved);
    assert!(
        offered_saved
            .iter()
            .any(|entry| entry.provider == "google" && entry.id == "gemini-2.5-flash"),
        "saved unserved model stays offered"
    );
}

/// 6. Labels (C16).
#[test]
fn model_labels() {
    let siblings = vec![
        "claude-opus-4-5".to_owned(),
        "claude-opus-4-5-20251001".to_owned(),
    ];
    assert_eq!(
        catalog_model_label("claude-opus-4-5", Some("Claude Opus 4.5 (latest)"), &siblings),
        "Claude Opus 4.5 (auto-updates)"
    );
    assert_eq!(
        catalog_model_label("gemini-flash-latest", Some("Gemini Flash Latest"), &[]),
        "Gemini Flash (auto-updates)"
    );
    assert_eq!(
        catalog_model_label("qwen-max-latest", Some("Qwen Max Latest (Qwen3.8 Max)"), &[]),
        "Qwen Max (auto-updates)"
    );
    assert_eq!(catalog_model_label("latest", Some("latest"), &[]), "latest");

    let preview_siblings = vec!["foo-flash".to_owned(), "foo-flash-preview".to_owned()];
    assert_eq!(
        catalog_model_label("foo-flash", Some("Foo Flash Latest"), &preview_siblings),
        "Foo Flash"
    );
}

/// 7. Allow list (C23).
#[test]
fn allowlist_filtering() {
    let catalog = load(&empty_env());
    let allow = ProviderAllowlist::from_raw(Some("OpenAI, azure-openai-responses ,ollama-cloud"));
    let entries = catalog.entries(&allow);
    let providers: HashSet<&str> = entries.iter().map(|entry| entry.provider.as_str()).collect();
    assert_eq!(providers, ["openai", "azure"].into_iter().collect::<HashSet<_>>());

    let allow = ProviderAllowlist::from_raw(Some("openai-compatible,deepinfra"));
    let entries = catalog.entries(&allow);
    let placeholder = entries
        .iter()
        .find(|entry| entry.provider == "openai-compatible")
        .expect("placeholder survives");
    let presets = placeholder.endpoint_presets.as_ref().expect("presets stay");
    assert_eq!(presets.len(), 1);
    assert_eq!(presets[0].id.as_deref(), Some("deepinfra"));

    let allow = ProviderAllowlist::from_raw(Some(",,,"));
    assert!(allow.is_unrestricted());
    let golden_len: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/catalog.golden.json"))
            .expect("golden parses");
    assert_eq!(catalog.entries(&allow).len(), golden_len.len());
}

/// 8. The PI_DEFAULT_MODEL roster entry (C22).
#[test]
fn pi_default_entry() {
    let mut env = empty_env();
    env.pi_default_model = Some("acme/new-model".to_owned());
    let catalog = load(&env);
    let entries = catalog.entries(&ProviderAllowlist::unrestricted());
    let first = &entries[0];
    assert_eq!(first.provider, "openrouter");
    assert_eq!(first.id, "acme/new-model");
    assert_eq!(first.live, Some(true));
    assert_eq!(first.billing, "Configured via PI_DEFAULT_MODEL (acme/new-model).");
    assert_eq!(first.context_window, Some(DEFAULT_MODEL_CONTEXT_WINDOW));
    assert_eq!(first.recommended, None);
    assert_eq!(first.images, None);
    assert_eq!(first.max_tokens, None);
    assert_eq!(first.data_retention_control, Some(true));

    // A model the cards already list adds nothing.
    let plain = load(&empty_env());
    let listed = plain
        .first_card("openrouter")
        .expect("openrouter cards exist")
        .id
        .clone();
    let mut env = empty_env();
    env.pi_default_model = Some(listed);
    let catalog = load(&env);
    assert_eq!(
        catalog.entries(&ProviderAllowlist::unrestricted()).len(),
        plain.entries(&ProviderAllowlist::unrestricted()).len()
    );

    // Another provider adds nothing.
    let mut env = empty_env();
    env.pi_default_model = Some("acme/new-model".to_owned());
    env.pi_default_provider = Some("anthropic".to_owned());
    let catalog = load(&env);
    assert_eq!(
        catalog.entries(&ProviderAllowlist::unrestricted()).len(),
        plain.entries(&ProviderAllowlist::unrestricted()).len()
    );
}

/// 9. Local provider (C21).
#[test]
fn local_provider() {
    let mut env = empty_env();
    env.local_models = Some("m1, m2".to_owned());
    env.local_vision_models = Some("m2".to_owned());
    env.local_reasoning_models = Some("m1".to_owned());
    env.local_context_window = Some("8192".to_owned());
    let catalog = load(&env);
    let entries = catalog.entries(&ProviderAllowlist::unrestricted());
    let local_entries: Vec<&rakazo_contracts::models::ModelCatalogEntry> = entries
        .iter()
        .filter(|entry| entry.provider == "local")
        .collect();
    assert_eq!(local_entries.len(), 2);
    assert_eq!(local_entries[0].id, "m1");
    assert_eq!(local_entries[0].reasoning, Some(true));
    assert_eq!(local_entries[0].context_window, Some(8192));
    assert_eq!(local_entries[1].id, "m2");
    assert_eq!(local_entries[1].images, Some(true));
    assert_eq!(local_entries[1].reasoning, Some(false));
    assert_eq!(
        local_entries[1].thinking_levels,
        Some(vec![ThinkingLevel::Off])
    );
    // Local sits before openai-compatible (C19).
    let compat_at = entries
        .iter()
        .position(|entry| entry.provider == "openai-compatible")
        .expect("placeholder exists");
    let local_at = entries
        .iter()
        .position(|entry| entry.provider == "local")
        .expect("local exists");
    assert!(local_at < compat_at);

    let mut broken = env.clone();
    broken.local_max_tokens = Some("-1".to_owned());
    let error = Catalog::load(&broken).expect_err("negative limit is a start error");
    assert_eq!(
        error.message(),
        "RAKAZO_LOCAL_MAX_TOKENS must be a positive integer, received \"-1\""
    );
    let mut broken = env.clone();
    broken.local_max_tokens = Some("12x".to_owned());
    let error = Catalog::load(&broken).expect_err("junk limit is a start error");
    assert_eq!(
        error.message(),
        "RAKAZO_LOCAL_MAX_TOKENS must be a positive integer, received \"12x\""
    );

    let plain = load(&empty_env());
    assert!(
        !plain
            .entries(&ProviderAllowlist::unrestricted())
            .iter()
            .any(|entry| entry.provider == "local"),
        "no local entries without ids"
    );
}

/// 10. Live sibling resolution (C29, C30).
#[test]
fn live_siblings() {
    let catalog = load(&empty_env());
    let sibling = catalog
        .sibling("openai", "gpt-6-luna-2026-11-01")
        .expect("a dated variant finds its sibling");
    assert!(sibling.same_family);
    let listed = catalog.card("openai", "gpt-6-luna").expect("gpt-6-luna is listed");
    assert_eq!(sibling.card.context_window, listed.context_window);
    assert_eq!(sibling.card.max_tokens, listed.max_tokens);

    let unrelated = catalog
        .sibling("openai", "acme-unrelated-model-9000")
        .expect("an unrelated id still resolves a sibling");
    assert!(!unrelated.same_family);
    assert_eq!(unrelated.card.input, [InputKind::Text]);
    assert_eq!(unrelated.card.context_window, DEFAULT_MODEL_CONTEXT_WINDOW);
    assert!(unrelated.card.max_tokens <= 32_768);

    assert!(catalog.sibling("anthropic", "claude-acme-9000").is_none());
    assert!(catalog.sibling("openai", "text-embedding-3-small").is_none());
}

/// 11. Live entries (C31).
#[test]
fn live_entries() {
    let catalog = load(&empty_env());
    let settings = ModelSettings {
        images: Some(true),
        reasoning: Some(true),
        ..ModelSettings::default()
    };
    let entry = catalog
        .live_entry("openai", "gpt-6-luna-2026-11-01", &settings)
        .expect("live entry builds");
    assert_eq!(entry.live, Some(true));
    assert_eq!(entry.images, Some(true));
    let levels = entry.thinking_levels.clone().expect("levels present");
    assert!(levels.len() > 1, "a thinking model gets levels: {levels:?}");

    let entry = catalog
        .live_entry("openai", "gpt-6-luna-2026-11-01", &ModelSettings::default())
        .expect("live entry builds without settings");
    assert_eq!(entry.thinking_levels, Some(vec![ThinkingLevel::Off]));
}

/// Codex Spark availability by sign-in (C25), acceptance 12. The
/// bundled data (pi-ai 1.7.0) carries no spark row, and the TS golden
/// agrees, so the rule is checked on the availability function.
#[test]
fn codex_spark_availability() {
    use rakazo_adapters::models::catalog::catalog_model_available_for_auth;
    use rakazo_contracts::models::ModelCatalogAuth;

    let spark = "gpt-5.3-codex-spark";
    assert!(!catalog_model_available_for_auth(
        "openai-codex",
        spark,
        CatalogAuthKind::Oauth,
        Some(ModelCatalogAuth::Oauth),
    ));
    assert!(!catalog_model_available_for_auth(
        "openai-codex",
        spark,
        CatalogAuthKind::Disconnected,
        Some(ModelCatalogAuth::Oauth),
    ));
    assert!(!catalog_model_available_for_auth(
        "openai-codex",
        spark,
        CatalogAuthKind::Disconnected,
        Some(ModelCatalogAuth::Both),
    ));
    assert!(catalog_model_available_for_auth(
        "openai-codex",
        spark,
        CatalogAuthKind::ApiKey,
        Some(ModelCatalogAuth::Oauth),
    ));
    assert!(catalog_model_available_for_auth(
        "openai-codex",
        spark,
        CatalogAuthKind::Disconnected,
        Some(ModelCatalogAuth::ApiKey),
    ));
    assert!(catalog_model_available_for_auth(
        "openai-codex",
        "gpt-6-luna",
        CatalogAuthKind::Oauth,
        Some(ModelCatalogAuth::Oauth),
    ));
    assert!(catalog_model_available_for_auth(
        "openai",
        spark,
        CatalogAuthKind::Oauth,
        Some(ModelCatalogAuth::Oauth),
    ));

    // The catalog-level filter applies the same rule per slot.
    let catalog = load(&empty_env());
    let by_provider: HashMap<String, CatalogAuthKind> = [(
        "openai-codex".to_owned(),
        CatalogAuthKind::Oauth,
    )]
    .into_iter()
    .collect();
    let entries = catalog.available_for(
        &ProviderAllowlist::unrestricted(),
        &by_provider,
        &HashMap::new(),
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.id != "gpt-5.3-codex-spark"),
        "no spark entry survives a sign-in slot"
    );
}

/// 13. An unknown protocol loads as `Other` (card step 2).
#[test]
fn unknown_protocol_loads() {
    let card: ModelCard = serde_json::from_value(serde_json::json!({
        "id": "x-1",
        "name": "X 1",
        "api": "weird-proto",
        "provider": "hand",
        "baseUrl": "https://hand.example/v1",
        "reasoning": false,
        "input": ["text", "audio"],
        "cost": {"input": 1.0, "output": 1.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": 1000,
        "maxTokens": 100
    }))
    .expect("unknown protocol does not fail the load");
    assert_eq!(card.api, ModelApi::Other("weird-proto".to_owned()));
    assert_eq!(card.input[1], InputKind::Other("audio".to_owned()));

    let source = r#"{"version":"1.7.0","providers":[{"id":"hand","name":"Hand","apiKey":true,"oauth":null,"models":[{"id":"x-1","name":"X 1","api":"weird-proto","provider":"hand","baseUrl":"https://hand.example/v1","reasoning":false,"input":["text"],"cost":{"input":1.0,"output":1.0,"cacheRead":0.0,"cacheWrite":0.0},"contextWindow":1000,"maxTokens":100}]}]}"#;
    let catalog = Catalog::from_catalog_json(source, &empty_env()).expect("small catalog loads");
    let card = catalog.card("hand", "x-1").expect("card is found");
    assert_eq!(card.api, ModelApi::Other("weird-proto".to_owned()));
}
