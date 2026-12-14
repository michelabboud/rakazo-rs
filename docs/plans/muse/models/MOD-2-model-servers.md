# MOD-2 · Talking to model servers: allowed addresses, model lists, key checks, live catalogs

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-1 |
| Grade | **C** keys are sent to addresses that members type in. The tests below are written by Ari or Opus before the run |
| Size | 0 procedures · about 1,200 new lines |
| Files you may create or edit | new `crates/adapters/src/models/{endpoint,endpoint_transport,model_list,key_check,live_cache,live_catalog,codex_catalog}.rs`; `crates/adapters/src/models/mod.rs` (module lines); `crates/adapters/src/safe_http.rs` (only: make the address tests `is_public` and `is_blocked_hostname` `pub(crate)`); new `crates/adapters/tests/model_servers.rs` |
| Shared lines | none |

## Scope

Everything that asks a model server something other than a model call: which addresses are allowed, the HTTP client for them (also used by MOD-11 for streaming), the model list of a server, the check whether a key is accepted, and the cached live lists of API-key providers and of a ChatGPT account.

Not here: model calls (MOD-11); sign-in and token refresh (MOD-7, MOD-8); which connection's key is used (MOD-4, MOD-6).

## Today in Rust

- `crates/adapters/src/safe_http.rs`: `fetch_safe_http_request`, `assert_safe_web_url`, trait `ResolveHostname`, `SystemResolver`. It reads whole bodies and refuses every private address, so it cannot serve a member's own model server. Reuse its resolver trait, its address tests and its way of pinning the checked addresses (`send`, lines 196-250).
- `crates/adapters/src/models/` from MOD-1: `Catalog::{probe_base_url, live_entry, entries}`, the registry.
- `crates/contracts/src/models.rs`: `MODEL_KEY_REJECTED_ERROR`, `GOOGLE_KEY_AUTHENTICATION_ERROR`, `MODEL_KEY_FORMAT_ERROR`, `ModelSettings`, `model_output_leaves_input_room`.

## Tables

None. The caches are memory of the process; they hold lists, never keys.

## Behaviour

TS paths are below `packages/adapters/src/`. `P` = `runtime/pi/models/pi-openai-compatible-provider.ts`, `U` = `models/endpoints/openai-compatible-url.ts`.

### Addresses

| Id | Rule | TS |
|---|---|---|
| E1 | Text to URL: the normal form of a base URL is TS `normalizeOpenAiCompatibleBaseUrl` (open it through the import in `U:1-13`). Refusals, in this order: not a URL → `Model server URL must be an absolute HTTP(S) URL`; other scheme → `Model server URL must use http or https`; user or password → `Model server URL must not contain credentials`; cloud metadata host or a link-local address → `Base URL targets a blocked metadata or link-local host`. | `U:104-110, 150-169` |
| E2 | A host is *private* when it is loopback, `host.docker.internal`, ends in `.local`, is a non-public IP address, or is in `RAKAZO_OPENAI_COMPAT_PRIVATE_HOSTS` (comma list). A metadata host is never private. | `U:75-90` |
| E3 | A private host needs the operator's permission `allow_private` (from `MCP_ALLOW_PRIVATE_ENDPOINT`), else `Private model endpoints need MCP_ALLOW_PRIVATE_ENDPOINT=true on the API and worker.` | `U:112-119, 170-174` |
| E4 | A public host is refused when `RAKAZO_OPENAI_COMPAT_ALLOW_PUBLIC` is off (default on): `Public model endpoints are disabled on this server.` Exempt: the hosts of the presets still offered by the allow list, over `https` without a port. | `U:32-73, 175-179` |
| E5 | With an API key or custom headers a public host needs `https`. Two texts: with headers `OpenAI-compatible endpoints that send an API key or custom headers must use HTTPS. …`, else `OpenAI-compatible endpoints that send an API key must use HTTPS. …`; copy both in full. The test is repeated on the final request headers: a non-empty `authorization` or `x-api-key` counts as a key. | `U:129-148`, `P:281-320` |
| E6 | `RAKAZO_LOOPBACK_HOST`: a loopback host in the URL is replaced by this name; both the old and the new URL must pass E1 to E4. | `U:92-102`, `P:307-312` |
| E7 | Resolved addresses, checked on every connection and pinned for it: none → `Model server did not resolve to an address`; a metadata address → `Model server hostname resolved to a blocked metadata address`; a private name with any address that is public or link-local → `Local model server hostname resolved outside the private network`; a public name with any non-public address → `Public model server hostname resolved to a private address`. | `P:243-279` |
| E8 | Redirects are never followed; a redirect is an error. | `P:334-339, 751-756` |
| E9 | A private host is reached directly, a public one through the operator's proxy settings when there are any; the address check applies in both cases. | `P:322-376` |
| E10 | Custom headers replace request headers with the same name. They are valid only if `parse_model_headers` (TS `parseModelHeaders`) accepts them. | `P:313-333` |
| E11 | Connect limit 30 s. For a model stream there is no limit on the wait for headers or between parts here; the caller has its own (MOD-11). | `P:302-324`, `runtime/pi/pi-runtime-limits.ts:7-68` |

### Model list of a server

| Id | Rule | TS |
|---|---|---|
| L1 | `GET {base}/models`, 5 s for the whole list, `Accept: application/json`. With a key: `Authorization: Bearer`, or for the protocol `anthropic-messages` `x-api-key` plus always `anthropic-version: 2023-06-01`. | `P:711-749` |
| L2 | The list is `data`, else `models`; neither an array → `Model server response did not include a models list. {H}`. `{H}` is `You can still Connect with an explicit model id.` in all rows below. | `P:527-552` |
| L3 | Ids are trimmed; empty ones are skipped. Longer than 256 characters or too many → `Model server returned too many or overly long model ids`. Limits: 4,000 ids and 2 MiB; for pinned catalogs and presets 8,000 ids and 8 MiB. | `P:82-94, 553-559` |
| L4 | Too large (declared or read) → `Model server response is too large. {H}`; empty → `Model server returned an empty response. {H}`; not JSON → `Model server returned invalid JSON. {H}`; redirect → `Model server redirects are not allowed. {H}`; other status → `Model server returned {status}. {H}`; the 5 s are over → `Model server probe timed out. {H}`; refused connection → `Could not reach the model server. Check that it's running.` | `P:569-610, 651-677, 751-762, 791-799` |
| L5 | For `api.deepinfra.com` skip entries whose `metadata.tags` is a non-empty list without `chat`. | `P:531-535, 764-768` |
| L6 | Only for `anthropic-messages` follow pages: while `has_more` is true ask again with `after_id = last_id`. Empty, too long or repeated cursor, or an empty page → `Model server returned invalid pagination. {H}`. The id limit counts over all pages. | `P:743-790` |
| L7 | Before listing, presets whose list is public are checked with the key: `ollama.com` → `https://ollama.com/api/balance`, `api.deepinfra.com` → `https://api.deepinfra.com/v1/me`. No key, 401 or 403 → the rejected-key text; any other failure → `Could not verify the API key. Try again.` Skipped when the caller asks for details (its key was checked before). | `P:612-649, 724` |
| L8 | Details per model: window from `max_input_tokens`, `context_length`, `context_window` (first positive whole number); output from `max_tokens`, `max_output_tokens`, `top_provider.max_completion_tokens`; images from `capabilities.image_input.supported`, else `architecture.input_modalities` contains `image`; reasoning from `capabilities.thinking.supported`, else `supported_parameters` contains `reasoning`. An output that leaves no room for input is dropped. If the limits are out of range, keep only images and reasoning. Fields without an answer are left out. | `models/endpoints/listed-model-details.ts:10-59, 147-159` |
| L9 | Prices from a list: Concentrate's form, then OpenRouter's form. | `listed-model-details.ts:61-145` |
| L10 | A pinned provider (MOD-1 C12): without a list address `This provider cannot be tested without saving.`; first K1 to K4, then L1 with the larger limits and public hosts allowed. | `runtime/pi/models/pi-models.ts:179-196` |

### Key check

| Id | Rule | TS |
|---|---|---|
| K1 | A key with a character outside `!` to `~` → `That doesn't look like an API key. Paste only the key.` | `packages/contracts/src/models/model-provider.ts:10-19` |
| K2 | Only the providers `openrouter` (`https://openrouter.ai/api/v1/key`, bearer), `google` (`https://generativelanguage.googleapis.com/v1beta/models`, `x-goog-api-key`) and `deepseek` (`https://api.deepseek.com/models`, bearer) have a check. Others pass. 30 s, no redirect. | `models/model-provider-registry.ts:183-187, 222-226, 278-280`, `pi-models.ts:145-171` |
| K3 | 401 or 403 → the rejected-key text. Google: 401 reads at most 4,096 bytes within 1 s; reason `ACCESS_TOKEN_TYPE_UNSUPPORTED` in `error.details[]` → the Google text, else rejected; 400 with reason `API_KEY_INVALID` → rejected. | `model-provider-registry.ts:122-123, 316-360` |
| K4 | A provider that does not answer, or answers with another status, does not block saving. Only a call the member cancelled gives `Could not verify the API key. Try again.` | `pi-models.ts:144, 160-176` |

### Live catalogs

| Id | Rule | TS |
|---|---|---|
| V1 | `RAKAZO_LIVE_MODEL_CATALOG`: empty, `on`, `true`, `1`, `yes` → on; `off`, `false`, `0`, `no` → off; anything else is a start error `RAKAZO_LIVE_MODEL_CATALOG must be on or off`. | `runtime/pi/models/pi-live-cache.ts:6-11` |
| V2 | The cache: a fresh entry is answered at once. A stale one is answered at once while one fetch per key renews it. A missing one waits up to `wait`; then "unknown" (the fetch goes on and fills the cache). A failed fetch keeps the old list and tries again after the failure time. An entry older than `stale max age` is no longer answered. At most 256 entries and 256 running fetches; the oldest entry goes first. | `pi-live-cache.ts:17-95` |
| V3 | `invalidate(prefix)` removes entries and forgets running fetches with that key prefix; their late result is thrown away. | `pi-live-cache.ts:32-36, 60-63` |
| V4 | API-key providers: 6 h, failure 10 min, wait 1.5 s, deadline 5 s, stale 24 h. Key `{provider}:{secretId}:{sha256 hex of the stored ciphertext}`. A list counts only if it has at least a quarter (rounded up) of the provider's bundled ids. | `runtime/pi/models/pi-live-catalog.ts:56-63, 160-211, 254-270` |
| V5 | ChatGPT account: `GET https://chatgpt.com/backend-api/codex/models?client_version=0.169.1` with bearer, `chatgpt-account-id`, `originator: rakazo`; 12 s, 1 MiB, no redirect. Cache 15 min, failure 1 min, wait 1.5 s, deadline 22 s, stale 4 h, key `{userId}:{accountId}`. An expired token makes no request, gives "unknown" without a failure entry, and calls `on_expired`. | `runtime/pi/models/pi-codex-catalog.ts:22-40, 88-135, 223-292` |
| V6 | Reading that answer: at most 128 models; every entry needs `visibility` (text) and `supported_in_api` (bool); keep only `list` and true; slug 1 to 1,024 printable characters; at most 16 efforts `^[A-Za-z0-9._-]{1,64}$`; window a whole number 1 to 4,294,967,295; modality and tier lists at most 32 texts. One malformed entry makes the whole answer "unknown". Missing modalities mean "unknown", not "no images". | `pi-codex-catalog.ts:137-220` |
| V7 | Merge for API-key providers: an entry with `catalogProbe` stays when its governing connection has no trusted list, or the list has it, or it is a saved choice. Ids of a trusted list that the cards lack are added (chat ids with a sibling), after the provider's entries, sorted by id with numbers compared as numbers. | `pi-live-catalog.ts:31-54, 98-150` |
| V8 | Merge for a ChatGPT account: a list that shares no id with the cards is ignored. Otherwise an `openai-codex` entry is available exactly when that connection's list has it, also one that C25 of MOD-1 hides. Level, window and image answers of the list replace those of the card. | `pi-codex-catalog.ts:428-506` |
| V9 | First model of a new ChatGPT connection: the wanted one if listed; else the recommended one if listed; else the first; without a trusted list the wanted one. | `pi-codex-catalog.ts:332-367` |

## Access

No procedure. `allow_private` and `allow_public` come from the operator's settings, never from a request.

## Transactions and order

No database. Callers must not hold a transaction while they call this module.

## Build steps

1. `endpoint.rs` (pure): `pub struct EndpointPolicy { allow_private, allow_public, private_hosts, loopback_host, preset_hosts }` with `from_env`; `pub fn check_url(raw, &EndpointPolicy) -> Result<Url, ConnectionSetupError>`; `pub fn require_https(&Url, has_key, has_headers, &EndpointPolicy)`; `pub fn check_addresses(&Url, &[IpAddr], &EndpointPolicy)`; `pub struct ConnectionSetupError(pub Cow<'static, str>)` (its text may be shown to the member).
2. `endpoint_transport.rs`: `pub struct ModelHttp<R: ResolveHostname>`; `pub async fn send(&self, ModelHttpRequest { method, url, headers, custom_headers, body, stream: bool, deadline }) -> Result<reqwest::Response, ModelHttpError>`. It resolves, checks, then connects with `resolve_to_addrs` to exactly those addresses, `redirect(none)`. Connections may be kept for the same origin and the same checked addresses only.
3. `model_list.rs`: `list_models(…) -> Vec<String>`, `list_model_details(…) -> BTreeMap<String, ListedModel>`, `listed_model_pricing`. 4. `key_check.rs`. 5. `live_cache.rs` generic with an injected clock; `live_catalog.rs`; `codex_catalog.rs`.
6. `pub fn safe_message(error, secrets: &[&str]) -> String`: hides every given secret in a text before it leaves the module (TS `sanitizeModelConnectionError`, used in `apps/api/src/models/model-credentials.ts:476-489`).

## Acceptance tests

`crates/adapters/tests/model_servers.rs`, with a local TCP server and a fake resolver.

1. The table of hosts: `http://127.0.0.1:11434`, `http://host.docker.internal`, `http://box.local`, `http://10.0.0.5`, a listed private host, a link-local address, the metadata names, `ftp://`, a URL with a user, each with and without `allow_private`: exact texts. (E1-E3)
2. Public off: `https://api.example.com` refused, `https://ollama.com/v1` allowed, `https://ollama.com:444/v1` refused, `ollama.com` refused when the allow list leaves the preset out. (E4)
3. A key or a header with public `http`: both texts; private `http` with a key is allowed. (E5)
4. The resolver answers [public, private] for a public name, and [private, public] for a private name: both refused, no connection is opened. A name that answers differently the second time is checked again. (E7)
5. A redirect is not followed and its target gets no request. (E8)
6. `RAKAZO_LOOPBACK_HOST` replaces the host and the replaced host is checked. (E6)
7. Lists: every error of L4 with its exact text; 4,001 ids; an id of 257 characters; declared length above the limit with a short body. (L2-L4)
8. Three pages for `anthropic-messages`; the same cursor twice; `has_more` for another protocol is ignored. (L6)
9. Details for both list forms, with an output larger than the window. (L8)
10. Key checks for the three providers: 200, 401, 403, 429, 500, no answer; Google 401 with and without the reason; a body of more than 4,096 bytes. (K2-K4)
11. Cache: two readers at once cause one fetch; a failed renewal keeps answering until the stale age; `invalidate` during a fetch: the late result is not stored; with `wait = 0` a miss answers at once and the next read has the list. (V2, V3)
12. A list with fewer than a quarter of the known ids is not used. (V4)
13. ChatGPT answer: one malformed entry → unknown; an expired token → no request and `on_expired` once; Spark appears when listed. (V5, V6, V8)
14. First model: the four cases of V9.
15. No error text, log line or `Debug` output contains the key or a header value used in tests 3, 7 and 10.

## Traps

- Checking the name and then letting the HTTP client resolve it again makes E7 worthless. Pin the checked addresses.
- `reqwest` follows up to ten redirects by default and reads proxy variables by itself; set both explicitly.
- 5 s in L1 cover all pages together, not each page.
- A cancelled call by the member is not a timeout; the texts differ.
- The cache key contains a hash of the ciphertext, not the key and not a hash of the key.
- `reqwest` may put the URL into its error text; a URL can hold a path that the member typed. Use only the fixed texts above.

## Open points

- The operator's own certificate settings for gateways (TS `pi-compatible-transport-pool.ts`) are not planned here; a server with a private certificate authority cannot be reached until they are. Report it, do not add it silently.
- V7 sorts with a number-aware comparison of English text. A simple comparison that treats runs of digits as numbers is enough; other differences from the TS order are acceptable.
