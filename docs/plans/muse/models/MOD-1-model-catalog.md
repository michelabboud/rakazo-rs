# MOD-1 · The model catalog: providers, models, limits, thinking levels

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing |
| Before the run (coordinator) | 1. `crates/adapters/Cargo.toml` gets `rakazo-contracts = { path = "../contracts" }` (an internal edge; one line in `Cargo.lock`). 2. The two generated files of step 1 below, plus `crates/adapters/src/models/data/LICENSE` and `SOURCE.md` (package `@earendil-works/pi-ai` 1.7.0, MIT, repository `github.com/earendil-works/pi`, folder `packages/ai`; the npm package itself has no license file, so it is taken from the repository at that version) |
| Grade | **A** pure data and pure functions, no database, no network |
| Size | 0 procedures · about 1,100 new lines without the data file |
| Files you may create or edit | new `crates/adapters/src/models/{mod,card,registry,catalog,allowlist,decision,local,ask}.rs`; new `crates/adapters/tests/model_catalog.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod models;` |

## Scope

The list of providers and models that every other package of this area reads: model cards (protocol, address, limits, prices, thinking levels), Rakazo's own table of provider facts, labels, which models are offered, and the deployment's provider allow list.

Not here: live lists of a provider or of an account, and checks of a key (MOD-2); which connection serves a model (MOD-4); the procedures `models.list` and `models.forRole` (MOD-5); requests to a model (MOD-11).

## Today in Rust

- `bins/api/src/rpc_rrsm.rs` (lines 230-232, 1068-1081) answers `models.list` from a short fixed list. Memory mode keeps it.
- `crates/contracts/src/models.rs` has the contract types. Reuse `ModelCatalogEntry`, `CompatibleEndpointPreset`, `ModelSignInSetup`, `ModelOAuthSignInMode`, `ModelRoutingField`, `ModelCatalogAuth`, `canonical_pi_provider_id`, `stored_pi_provider_ids`, `model_routing_id`, `model_output_leaves_input_room`, `DEFAULT_MODEL_CONTEXT_WINDOW` (262,144), `DEFAULT_MODEL_MAX_TOKENS` (4,096).
- `crates/adapters/src/pi_runtime.rs`: `LOCAL_PROVIDER_ID`, `OPENAI_COMPATIBLE_PROVIDER_ID` (keep there, re-use), and the validation of `RAKAZO_LOCAL_MODELS_URL` in `normalize_base_url`.

## Tables

None.

## Behaviour

TS paths are below `packages/adapters/src/` unless they start with `packages/`.

| Id | Rule | TS |
|---|---|---|
| C1 | Provider ids are canonical everywhere in this module: look up with `canonical_pi_provider_id`. A model is found by provider and exact id. | `runtime/pi/models/pi-model-compat.ts:52-56` |
| C2 | Correct the Google cards: for the protocols `google-generative-ai` and `google-vertex`, a thinking level whose mapped effort is a string other than `minimal`, `low`, `medium`, `high` (case-insensitive) becomes "not supported" (null). | `pi-model-compat.ts:6-25, 68-80` |
| C3 | Correct one Bedrock card: `in.anthropic.claude-haiku-4-5-20251001-v1:0` gets compat `supportsStrictMode: false`. | `pi-model-compat.ts:26-37` |
| C4 | A reasoning model with protocol `openai-completions` whose compat does not say `supportsDeveloperRole` gets `false`, except for the providers `openai`, `azure`, `openrouter`. | `pi-model-compat.ts:38-66` |
| C5 | Supported thinking levels of a card: not reasoning → `["off"]`. Else from `off, minimal, low, medium, high, xhigh, max` in this order: a level mapped to null is out; `xhigh` and `max` are in only when the map names them; the rest is in. | pi-ai `models.js:716-728` (copied into this table; nothing to open) |
| C6 | Clamp a level to a card: the level itself when supported; else the next higher supported one; else the next lower one; else the first supported, else `off`. An unknown level gives the first supported. | pi-ai `models.js:729-751` |
| C7 | Price of a call: choose the tier with the highest `inputTokensAbove` that is below input + cache read + cache write; input, output, cache read at the tier's rate per million; cache write at its rate, the one-hour part of it at 2 × the input rate. | pi-ai `models.js:691-715` |
| C8 | Highest possible price: over the base price and all tiers, the highest of input, cache read and cache write (× 2 when writes are kept one hour) × input tokens, plus the highest output rate × output tokens, per million. Unknown (`None`) when a rate is negative or not finite, or when no rate anywhere is above 0. | `runtime/pi/usage/pi-usage.ts:740-769` |
| C9 | A model serves agents unless: its id ends in `:batch`; or the provider is `opencode` and both input and output price are 0; or the registry lists it under `unserved_models`. | `runtime/pi/models/pi-models.ts:85-96` |
| C10 | `hidden(provider, id)`: the bundled model fails C9, or the live id fails it by its id alone. `offered(entries, saved)` removes hidden entries unless `provider:id` is in `saved`. | `pi-models.ts:98-113` |
| C11 | `credits_can_price(provider, id)`: the bundled price is known (C8 with 0 tokens). With approved credit offerings configured the answer comes from them instead (a parameter; the billing area supplies it). | `pi-models.ts:118-123` |
| C12 | Address for a provider's public model list: over its models with protocol `openai-completions` or `openai-responses`, the base URL without trailing `/`; every one must be `https`, without user or password and without `{` or `}`; all must be the same, else there is none. None for `openai-compatible` and `local`. An entry of a provider that has one carries `catalogProbe: true`. | `pi-models.ts:198-225, 274-275, 317` |
| C13 | `is_catalog_base_url(provider, url)`: the trimmed url without trailing `/` is one of the base URLs of that provider's cards. | `pi-models.ts:130-134, 276-281` |
| C14 | Entry fields: `provider`; `providerName` = registry display name or the package's name; `subscriptionName`, `subscriptionNameId`; `id`; `recommended` (true or false, always present); `label` (C16); `billing` (C17); `auth`: `both` when key and sign-in exist, `oauth` when only sign-in, else `api-key`; `oauthLabel` = registry login label, else the package's login label, else its sign-in name; `authHint` = `Custom server` for `openai-compatible`, else the registry hint; `subscription` (true or false); `signIn` and `signInSetup` from the registry; `reasoning`; `thinkingLevels` (C5); then for every provider but `openai-compatible` `images`, `contextWindow`, `maxTokens`; `routingFields`; `dataRetentionControl: true` only for `openrouter`. | `pi-models.ts:258-322` |
| C15 | The sign-in of provider `openai` is not counted (subscription sign-in stays with `openai-codex`). | `runtime/pi/models/model-auth-resolution.ts:269-273` |
| C16 | Label: the model's name (else id). A trailing "latest" mark is removed: the last match of `\blatest\b`, optional `)`, optional `( … )` at the end, case-insensitive, together with the spaces, `(`, `/` and `-` before it. If nothing is left, keep the label. If the id is an alias, add ` (auto-updates)`. An id is an alias when it ends in `-latest` or `/latest` (case-insensitive), or another id of the provider is `{id}-` + 4 to 8 digits. | `pi-models.ts:352-396` |
| C17 | Billing text: the registry's sign-in text when there is a sign-in (it is the empty string for `anthropic`); `local`: `Runs on infrastructure configured by the server operator. No model charges from Rakazo.`; `openai-compatible`: `Runs on a URL you control. Rakazo does not pay for model usage.`; sign-in only: `{name} subscription login is not in the Rakazo UI yet. Skip if this deployment already has credentials.`; with a key: `Uses your {name} API key. Rakazo does not pay for model usage.`; else `Uses your {name} key. Rakazo does not pay for model usage.` | `pi-models.ts:398-418` |
| C18 | Routing fields: `google-vertex` `["projectId","region"]`; `cloudflare-ai-gateway` `["accountId","gatewayId"]`; `cloudflare-workers-ai` `["accountId"]`. | `models/model-provider-registry.ts:228-232`, `models/endpoints/cloudflare-ai-gateway.ts:36-40` |
| C19 | Order: the provider order of the generated file, then `local` (if configured), then `openai-compatible`; inside a provider the file's order. | `pi-models.ts:255-257` |
| C20 | `openai-compatible` has one placeholder entry: id `custom`, label `Custom model id`, `placeholder: true`, and the three presets: `ollama-cloud` "Ollama Cloud" `https://ollama.com/v1`; `concentrate` "Concentrate AI" `https://api.concentrate.ai/v1` with `publicModels: true`, `apiProtocol: "responses"`; `deepinfra` "DeepInfra" `https://api.deepinfra.com/v1/openai`. Each id in `RAKAZO_OPENAI_COMPATIBLE_VISION_MODELS` (comma list) other than `custom` adds an entry of the same kind. | `models/endpoints/openai-compatible-url.ts:20-30`, `runtime/pi/models/pi-openai-compatible-provider.ts:420-442` |
| C21 | `local` exists only when the operator names models in `RAKAZO_LOCAL_MODELS` (comma list, trimmed, empty parts dropped, order kept). Card: protocol `openai-completions`, base URL `RAKAZO_LOCAL_MODELS_URL` (default `http://127.0.0.1:11434/v1`), price 0, window `RAKAZO_LOCAL_CONTEXT_WINDOW` (32,768), output `RAKAZO_LOCAL_MAX_TOKENS` (4,096), images by `RAKAZO_LOCAL_VISION_MODELS`, reasoning by `RAKAZO_LOCAL_REASONING_MODELS`. A reasoning model has compat `supportsDeveloperRole:false, supportsReasoningEffort:true, thinkingFormat:"openai"` and the level map `off→none, xhigh→xhigh, max→max`; any other `supportsDeveloperRole:false, supportsReasoningEffort:false`. A limit that is no positive integer is a start error: `{NAME} must be a positive integer, received "{raw}"`. | `runtime/pi/models/pi-local-provider.ts:14-92, 119-140`, `pi-local-provider-id.ts:20-31` |
| C22 | `PI_DEFAULT_MODEL` set, `PI_DEFAULT_PROVIDER` empty or `openrouter`, and the model not in the OpenRouter cards: one entry is put first: provider `openrouter`, name `OpenRouter`, label by C16, billing `Configured via PI_DEFAULT_MODEL ({id}).`, auth `api-key`, `subscription:false`, `reasoning:true`, levels `off, minimal, low, medium, high`, window 262,144, `live:true`, `dataRetentionControl:true`. No `recommended`, no `images`, no `maxTokens`. | `pi-models.ts:324-347` |
| C23 | Allow list `RAKAZO_MODEL_PROVIDER_ALLOWLIST`: comma list, trimmed, lower case, canonical; empty or unset means every provider. The catalog leaves out other providers, and a preset stays only when its id is in the list. Refusal everywhere: 400 `This model provider is not allowed on this server.` with data code `model_provider_not_allowed`. | `models/model-provider-allowlist.ts:10-35, 78-88`, `pi-models.ts:227-243`, `openai-compatible-url.ts:48-59` |
| C24 | `carried_bot_pin` and `carried_routine_pin` (a copied bot or routine keeps its pin only when the provider is allowed; a bot keeps its thinking level either way, a routine loses it with the pin). | `model-provider-allowlist.ts:37-76` |
| C25 | Availability by sign-in: for `openai-codex`, the model `gpt-5.3-codex-spark` is not available when the connection is a sign-in, or when nothing is connected; with an API key it is. Text `This model is not available with your current sign-in. Choose another model in Settings.` | `runtime/pi/models/pi-catalog-availability.ts:7-62` |
| C26 | The registry table itself: display name, subscription name and id, recommended model, review model, subscription model with level, unserved models, deployment key variable and model, host credentials, sign-in (mode, label, hint, billing, setup), routing, data retention, media kinds. Copy all rows. | `model-provider-registry.ts:138-308` |
| C27 | The scripted entry (only offered when the server runs the scripted runtime): `scripted`/`scripted`, name `Scripted`, label `Scripted runtime (local verification)`, billing `No model charges. Deterministic fixture for tests.`, `api-key`, `subscription:false`. | `pi-models.ts:420-428`, `apps/api/src/routes/context.ts:194-199` |
| C28 | Decision models (`protocol: "decisions"`) for the approval role: the catalog half of each spec. | `approvals/decision-models.ts:18-29`, `approvals/decision-specs.ts:9-14` (its imports name the spec files) |
| C29 | Closest sibling of a model the cards do not list (used by MOD-2 and MOD-10): id must be a chat id (next row) and not a decision model; siblings are the provider's cards of protocol `openai-completions`, `openai-responses` or `openai-codex-responses`, all with the same `https` base URL without user, password or braces, else none. Take the sibling with the longest common prefix (first wins). Same family = both ids equal after removing a trailing `-YYYY-MM-DD`, `-` + 4 to 8 digits, or `-latest`. Same family: reasoning, inputs, window and output from the sibling. Else: no reasoning, text only, window 262,144, output min(sibling, 32,768). Id and name are the new id. | `runtime/pi/models/pi-live-model.ts:46-101` |
| C30 | Chat id: 1 to 1,024 printable ASCII characters without space, and none of the words in the expression of line 10 (case-insensitive). Port the expression by hand; `regex` is not a dependency. | `pi-live-model.ts:6-14` |
| C31 | `live_entry(provider, id, settings)`: the first entry of the provider with the new id, label by C16 without sibling ids, `live: true`, reasoning and images from C29 unless the saved settings say otherwise, levels only when the settings say reasoning (else `["off"]`), window and output from C29. | `runtime/pi/models/pi-live-catalog.ts:65-95`, `pi-live-model.ts:16-44` |

## Access

No procedure. Everything here is the same for every caller.

## Transactions and order

None. The catalog is built once per process (`OnceLock`); environment values are read at that moment. The allow list is read from a value passed in, so tests do not change the process environment.

## Build steps

1. **Data (coordinator, before the run).** A Node script run in the TS repository writes two files: `crates/adapters/src/models/data/catalog.json` = `{"version":"1.7.0","providers":[{"id","name","apiKey":bool,"oauth":null|{"name","loginLabel","isSubscription"},"models":[…]}]}` from `builtinProviders()` in its order, chat models only, each model as the package gives it; and `crates/adapters/tests/fixtures/catalog.golden.json` = the result of `listPiCatalog()` with every environment variable of this file unset. You only read them.
2. `card.rs`: `pub struct ModelCard { id, name, api: ModelApi, provider, base_url, reasoning, input: Vec<InputKind>, cost: ModelCost, context_window: i64, max_tokens: i64, thinking_level_map: BTreeMap<String, Option<String>>, compat: serde_json::Map<String, Value>, headers, prompt_cache, input_limits }`. `ModelApi` has one variant for each protocol in the file and `Other(String)`; unknown protocols must not fail the load. `supported_thinking_levels(&ModelCard)`, `clamp_thinking_level(&ModelCard, &str)`, `calculate_cost(&ModelCost, &TokenCounts) -> CostParts`, `maximum_call_cost(&ModelCost, input, output, one_hour: bool) -> Option<f64>`.
3. `registry.rs`: `pub struct ProviderFacts { … }`, `pub fn provider_facts(id: &str) -> Option<&'static ProviderFacts>`. The key check and the media functions are not functions here but small enums (`KeyCheck::{OpenRouter, Google, DeepSeek}`, `MediaKinds { images: bool, video: bool }`); MOD-2 and the media area implement them.
4. `allowlist.rs`, `decision.rs`, `local.rs`, then `catalog.rs`: `pub struct Catalog`, `Catalog::load(env: &CatalogEnv) -> Result<Catalog, CatalogError>`, `pub fn entries(&self, allow: &ProviderAllowlist) -> Vec<ModelCatalogEntry>`, `pub fn card(&self, provider, id) -> Option<&ModelCard>`, `first_card(provider)`, `sibling(provider, id) -> Option<Sibling>`, `live_entry(…)`, `probe_base_url`, `is_catalog_base_url`, `hidden`, `offered`, `is_recommended`, `available_for(auth_by_provider, auth_by_model)`. `CatalogEnv` is a struct of optional strings with `from_process_env()`.
5. Check: the golden test passes field by field, including absent fields.

6. `ask.rs`: only the types below, so that other areas can build against them before MOD-13 exists. No `Debug`, no `Serialize` on `BotModel`. `AbortSignal` and `BoxFuture` are those of `crates/adapters/src/types.rs`.

```rust
#[derive(Clone)]
pub struct AskScope { pub user_id: String, pub space_id: String, pub bot_id: String }

/// The model a bot uses outside a run, opened for `user_id`. Never log or store it.
#[derive(Clone)]
pub struct BotModel {
    pub model: AgentRunModel,               // agent_runtime.rs
    pub context_window: Option<u64>,        // saved, else the card's
    pub max_output: Option<u64>,            // saved, else the card's
}
impl BotModel {
    pub fn secret_values(&self) -> Vec<String>;   // key, token, header values; empty ones left out
    pub fn recipient(&self) -> (&str, Option<&str>);   // provider, base address: input of ACC-7's recipient rule
}

pub struct Ask {
    pub operation_id: String,               // also run id and thread id of the call
    pub kind: UsageOperationKind,           // Answer or Setup
    pub instructions: String,
    pub prompt: String,
    pub max_output: Option<u64>,            // None: the model's own limit
    pub thinking_off: bool,
}

pub enum AskError {
    NoModel,                                // nothing configured, or only the scripted runtime
    Refused(String),                        // final; the text may be shown to the person
    Temporary(String),                      // may work later; sanitised, for the log
    Cancelled,
}

pub trait AskModel: Send + Sync {
    fn scripted(&self) -> bool;
    fn bot_model<'a>(&'a self, scope: &'a AskScope, signal: AbortSignal) -> BoxFuture<'a, Result<BotModel, AskError>>;
    /// One request without history and tools. The text may be empty. Usage is stored before this returns.
    fn ask<'a>(&'a self, scope: &'a AskScope, model: &'a BotModel, ask: Ask, signal: AbortSignal) -> BoxFuture<'a, Result<String, AskError>>;
}
```

   A `FakeAskModel` (answers from a list, records what it was asked) stands beside it behind `#[cfg(any(test, feature = "test-support"))]` only if the crate already has such a feature; else each area writes its own fake.

## Acceptance tests

`crates/adapters/tests/model_catalog.rs`

1. With an empty environment `entries` equals `catalog.golden.json`: same length, order, and the same JSON objects (C1-C5, C12-C20, C26).
2. Level rules: a card with map `{off:null, xhigh:"xhigh"}` gives `minimal, low, medium, high, xhigh`; clamping `off` there gives `minimal`; clamping `max` gives `xhigh`; an unknown word gives `minimal`; a card without reasoning always gives `off`. (C5, C6)
3. Price with a tier above 272,000 input tokens: exactly 272,000 uses the base price, 272,001 the tier; a one-hour cache write costs 2 × input. (C7)
4. Highest price: all rates 0 → none; a negative rate → none; two tiers → the higher rate of each kind, also when they come from different tiers. (C8)
5. `opencode` model with price 0 hidden, with a price offered; `x:batch` hidden; `groq` `llama-3.1-8b-instant` hidden, and offered again when `groq:llama-3.1-8b-instant` is saved. (C9, C10)
6. Labels: `Claude Opus 4.5 (latest)` with a dated sibling id → `Claude Opus 4.5 (auto-updates)`; `Gemini Flash Latest` with id `gemini-flash-latest` → `Gemini Flash (auto-updates)`; `Qwen Max Latest (Qwen3.8 Max)`; a name that is only `latest` stays; a `-preview` sibling does not make an alias. (C16)
7. Allow list `OpenAI, azure-openai-responses ,ollama-cloud`: only `openai` and `azure` remain, and no `openai-compatible`; with `openai-compatible,deepinfra` the entry has one preset. A list of only commas allows everything. (C23)
8. `PI_DEFAULT_MODEL=acme/new-model`: first entry as C22; a model the cards have adds nothing; provider `anthropic` adds nothing. (C22)
9. Local: ids, limits, vision, reasoning; `RAKAZO_LOCAL_MAX_TOKENS=-1` and `12x` are errors with the exact text; without ids no entry. (C21)
10. Sibling: `gpt-6-luna-2026-11-01` takes the limits of `gpt-6-luna`; an unrelated id gets text only, 262,144 and at most 32,768; provider `anthropic` gives none; an embedding id gives none. (C29, C30)
11. `live_entry` with settings `{images:true, reasoning:true}` has levels and images; without settings `["off"]`. (C31)
12. Codex Spark: hidden for a sign-in and when disconnected, shown for a key. (C25)
13. An unknown protocol in a small test file loads as `Other` and does not fail. (step 2)

## Traps

- The thinking level map has three states: level missing, level null, level with a string. Missing means "supported under its own name" except for `xhigh` and `max`. A `HashMap<String, String>` loses the null.
- `recommended` is written as `false`, not left out; `images` is left out for `openai-compatible`. The golden file shows it.
- Model ids are compared exactly; provider ids are compared after the Azure rename.
- `input` in a card is a list of words; unknown words must not fail the load.
- The data file is about 1 MB: parse it once, never per request.

## Open points

- Protocols that no Rust client speaks yet (Bedrock, Vertex, Azure, Mistral, `pi-messages`) stay in the catalog as in TS. MOD-11 decides what a run answers for them.
- Updating the data later means running the script again with the new package version; `SOURCE.md` says how.
