# MEM-4 · Live memory services: connection, Supermemory, Mnemoverse, and which one a space uses

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-3 (`crates/adapters/src/mcp/guarded_http.rs`, `crates/core/src/redaction.rs`) |
| Grade | **C**: stored keys are sent to an address a person typed. Tests 1-8 below must exist before the run; deep review after it. |
| Size | a library, no procedure; about 1,350 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/memory/mod.rs`, `crates/adapters/src/memory/{service_endpoint,http,settings_form,supermemory,mnemoverse}.rs`, `crates/db/src/memory_connections.rs`, `crates/db/tests/pg_memory_connections.rs`; edit `crates/adapters/src/memory_providers.rs` (only `prepare_memory_connection`, `CreatedMemoryProvider`, `create_memory_provider` and their tests), `crates/adapters/src/mcp/guarded_http.rs` (only one read accessor, see Build steps) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod memory;` · `crates/db/src/lib.rs`: `pub mod memory_connections;` |

## Scope

1. How a self-hosted memory server is classified, pinned and called.
2. One bounded JSON request for all services.
3. The settings-form check the API runs before it connects.
4. The live Supermemory and Mnemoverse providers: check a connection, recall, save, forget, purge.
5. The database side: which connection a space uses, with opened credentials.

Not in it: Honcho and Hindsight (MEM-5), Serenity (MEM-6), the five procedures (MEM-7), use in jobs and runs (MEM-8, MEM-9).

## Today in Rust

- `crates/adapters/src/memory_providers.rs` has the descriptors, the credential targets, `memory_connection_identity`, the trait `SemanticMemoryProvider`, the request builders `supermemory_*_shape(s)` and `mnemoverse_*_shape`, name functions (`supermemory_durable_container_tags`, `mnemoverse_recall_domains`, …) and a fake. Nothing is sent. `create_memory_provider` always fails. Keep the builders and use them.
- `prepare_memory_connection` there differs from TS: it demands a `mode` for Honcho and Hindsight (absent means cloud), and it drops settings. Replace it with a dispatch to the per-service `prepare` functions; a service without a live module yet returns `Err("Memory provider \"<id>\" is not available.")`.
- `crates/adapters/src/safe_http.rs` `fetch_safe_http_request` reaches public HTTPS only. CON-3's `guarded_http` adds private endpoints behind a setting.
- Secrets: `rakazo_auth::secret_seal::open_secret(key, record_id, ciphertext)`.

## Tables

- `space_memory_configs`: `id, spaceId` (unique)`, userId, provider, settings` jsonb, `secretId` (unique)`, defaultMemoryScope ("isolated"|"shared"), createdAt, updatedAt`.
- `secrets`: `id, userId?, organizationId?, spaceId?, kind, ciphertext, createdAt`. A space's connection: `kind = 'memory-provider'`, sealed JSON object of strings (older ones: the bare Supermemory key). An account's: `kind = 'memory-provider-account'`, `spaceId` and `organizationId` null, sealed JSON `{provider, settings, credentials, defaultMemoryScope}`.
- `space_members`: `role` may hold several roles separated by commas.

## Behaviour

Files are in `/home/michel/projects/rakazo/packages/adapters/src/`. E = `network/local-service-endpoint.ts`, H = `memory/memory-http.ts`, F = `memory/memory-provider-factory.ts`, SC/SP = `providers/memory/supermemory/supermemory-client.ts` / `-memory-provider.ts`, MC/MP = the same two for `mnemoverse`.

### Self-hosted address

| Id | Rule | TS |
|---|---|---|
| E1 | Base URL: http or https, no user, password, `?` or `#`; else "Memory base URL must use HTTP(S) without credentials, a query, or a fragment." | E 64-79 |
| E2 | A metadata host, or a link-local literal address: "Local mode cannot target a blocked address." Checked without DNS first, and again for every resolved address. | E 100-105, 145-147 |
| E3 | `localhost`, 127.0.0.0/8 and `::1` are private without DNS. Otherwise resolve with 10 s; failure or no address: "Memory base URL did not resolve to an address." | E 34, 107-144 |
| E4 | Public: not a reserved local name (`localhost`, `*.localhost`, `*.local`, `*.internal`) and every address public. Then HTTPS is required: "A public memory base URL must use HTTPS." | E 150-156 |
| E5 | Any other case with at least one public address: "Local mode requires a loopback or private-network address." All non-public: private. | E 157-160 |
| E6 | A private server needs the operator's setting `MCP_ALLOW_PRIVATE_ENDPOINT=true`; else the typed error `PrivateEndpointRequired` "This memory provider endpoint requires operator authorization." | E 185-187; `serenity-memory-provider.ts:29-35` |
| E7 | Saved trust: `endpointTrust: "public"` is stored only for a public server; its absence means private. Before later use the server is classified again and must have the saved trust; if not: "Memory base URL no longer resolves to a public address." or E5's text. | E 90-97, 168-189, 206-216 |
| E8 | One provider object classifies its host once, keeps the addresses and sends every request to them. Several first callers share one check. A failed check is tried again by the next caller. The check belongs to nobody: a caller that gives up does not end it. | E 312-364 |
| E9 | A refused address is logged as `egress.refused` with host and reason, never the URL. | `network/network-address.ts:111-119` |

### Request

| Id | Rule | TS |
|---|---|---|
| H1 | JSON body, `Authorization: Bearer <key>` only for a non-empty key, no redirect followed, one deadline over connecting and reading, cancelled by the caller's signal. | H 20-52 |
| H2 | Outcome is a value: `Ok{status, data}`, `Status(code)`, or `Broken{read: bool}`. Not 2xx: the body is not read. 1 MiB at most: "<service> response is too large." | H 3-12, 53-66 |
| H3 | The hosted service goes through `safe_http`, everything else through E8. A self-hosted connection must not name the hosted service's origin. | SC 56-87; SP 70-76 |

### Settings form

| Id | Rule | TS |
|---|---|---|
| F1 | Only visible, non-secret fields are checked. Visible: no `visibleWhen`, or the controlling field's value (its default when empty or unknown) equals the given one, or is not empty when no value is given. | `packages/core/src/models/provider-settings-form.ts:20-52`; F 74-88 |
| F2 | In this order: select or toggle with a value that is not a choice → `<key> is not one of its choices`; empty and required → the field's `requiredMessage`, else `<key> is required`; shorter or longer than allowed → `<key> is the wrong length`; a failed pattern → the check's message. | same file 77-103; F 79-87 |
| F3 | The two patterns in use are matched by hand: `^[A-Za-z0-9_-]{1,512}$`, and "neither `rakazo-shared` nor starting with `bot-`". An unknown pattern is an error in a unit test over all descriptors. | `honcho-memory.ts:20-23, 64-71` |

### Supermemory

| Id | Rule | TS |
|---|---|---|
| S1 | `mode` must be `cloud` or `local` ("mode must be cloud or local"); key trimmed, "apiKey is required", "apiKey must contain at least 8 characters"; local: "baseUrl is required", "Local mode cannot use the Supermemory Cloud URL.", E1, E2. | SP 52-84 |
| S2 | Check a connection: GET `/namespaces?limit=1` (refused: `Supermemory rejected the connection: <status>`; not reached: `Supermemory is unreachable: <reason>`), then DELETE of the namespace `rakazo:delete-probe:<random uuid>`, where 404 is success and 403 gives "Supermemory needs an owner or admin API key to delete memory from cleared conversations." | SP 94-112; SC 206-224, 327-339 |
| S3 | Saved settings: `mode`, `baseUrl`, and E7's trust. Nothing else. | SP 113-116 |
| S4 | Paths: base path without trailing slashes + `/ns/<encoded tag>` + suffix. Timeout 15 s. | SC 7, 41-54 |
| S5 | Recall: blank query → nothing, no request. Tags: shared `rakazo:workspace:<space>` then `rakazo:<bot>`; isolated only the second; plus `rakazo:<bot>:history:<generation>` when a generation is given. All tags at once. One answer is enough; none: the errors joined by `; `. | SP 134-150, 192-222; SC 157-183 |
| S6 | Body: `query, searchMode: "memories", threshold: 0.6, limit` (1 to 5). Text is `memory`, else `chunk`, trimmed; blank ones dropped. An id counts only if it matches `[A-Za-z0-9_-]{1,128}`. | SC 90-155 |
| S7 | Equal text found twice: the highest score, and the copy that has an id. Sorted by score, cut to the limit. An id and its tag are returned only for durable tags, not for history. | SC 184-203; SP 212-219 |
| S8 | Save: POST `/document` with `{content, dreaming: "instant"}` to all tags at once; a history save only to its generation's tag. Blank: "Supermemory save skipped: memory content is empty." Over 10,000 characters and not history: "Supermemory save skipped: memory content is longer than 10000 characters. Save a shorter fact."; history is cut instead. Failures: `<tag>: <error>` joined by `; `. | SP 224-250; SC 282-325 |
| S9 | Forget: "id is required"; bad id "Invalid Supermemory memory id."; an entity that is not one of the bot's durable tags "That memory belongs to another bot or Space.". Look the id up in the named tag, else in all. Not found: "No memory with that id was found in this bot's memory. Pass the entity from its recall citation." Already forgotten: success. | SP 256-293 |
| S10 | Then in each durable tag one search for the same text; copies with equal trimmed text and another id are forgotten first; the cited one last. A failure anywhere returns that error, so the same call can be repeated. | SP 294-312 |
| S11 | Forget request: DELETE `/memories` with `{ids}`; 403: "Supermemory refused to forget: the API key cannot write here."; `errors` in the answer: `Supermemory could not forget <n> of <m> memories.`; unreadable: "Supermemory returned an unreadable forget response." | SC 254-280 |
| S12 | Purge: each distinct generation's tag is deleted. Other failures: `Supermemory <action> failed: <status>` with action `search`, `save`, `forget`, `memory lookup`, `container delete`. | SP 314-333; SC 99-104 |

### Mnemoverse

| Id | Rule | TS |
|---|---|---|
| V1 | Key as S1, and only printable ASCII without spaces: "apiKey must be printable text without spaces". Header `X-Api-Key`, no bearer. 15 s. Saved settings are empty. | MP 32-50; MC 39-64 |
| V2 | Check: GET `/memory/stats`; 401 or 403: `Mnemoverse rejected the API key: <status>`. | MC 96-109 |
| V3 | Recall: domains `rakazo:space:<space>` (shared first) and `rakazo:bot:<bot>`; a name over 100 characters uses the SHA-256 hex of the id instead. Query cut to 5,000, `top_k` 1 to 20. Items with `superseded_by`, without id, text or domain, or of another domain are dropped. Answer without `items`: "Mnemoverse recall failed: unexpected response." | MP 60-85, 104-139; MC 66-127 |
| V4 | Equal text: higher relevance wins. One domain answering is enough (a warning names the other). | MP 118-151 |
| V5 | Save goes to one domain: the space's when shared, else the bot's. History: success without a request. `stored: true` is success; `stored: false` with reason `exact_duplicate` too; other reasons: `Mnemoverse did not store this memory: <reason>.`; anything else "Mnemoverse save failed: unexpected response." Blank and too long as S8 with its name. | MP 153-165; MC 134-165 |
| V6 | Forget: id must be a UUID ("Invalid Mnemoverse memory id."); entity check as S9; look up the domain; 404: success; another domain: "No memory with that id was found in this bot's memory."; then DELETE. Purge does nothing. | MP 167-200; MC 168-205 |

### Which connection a space uses

| Id | Rule | TS |
|---|---|---|
| R1 | The space's own row if there is one. Version: JSON `[config id, secret id, provider]`. | F 220-230 |
| R2 | Else the account record of the space's first owner by `createdAt` among members whose role list contains `owner`: the newest secret of the account kind. Version: JSON `["account", owner id, provider, sha256 hex of JSON of the credential pairs sorted by key]`. | F 231-264; `memory/account-memory-provider.ts:24-65` |
| R3 | An account record that opens but is not a valid connection counts as none, with a warning. Any other failure is an error to the caller. | F 241-250 |
| R4 | Space credentials: a JSON object with at least one text value; else, for Supermemory only, the whole text as `apiKey`; else `Stored credentials for memory provider "<id>" are invalid.` | F 158-177; SP 128-132 |
| R5 | Opening for use: a private endpoint without the operator's setting → none. Then E7's check → on failure none, with the warning "Semantic memory disabled: endpoint revalidation failed". Only then the credentials are opened and the provider is created with the version. Every call resolves again; nothing is cached. | F 273-297 |
| R6 | `connection_identity` = `memory_connection_identity(version, base url)`; Supermemory has one, Mnemoverse none. | SP 160; `memory/memory-provider-descriptor.ts:38-47` |

## Access

None here: the callers check. `memory_connections` takes a space id; R2 reads another user's record on purpose, and returns it only as a connection of that space. No function returns credentials together with a `Debug` or `Serialize` implementation.

## Transactions and order

Reads only. R1 and R2 use one connection and end before any request. Requests are never repeated here.

## Build steps

1. `service_endpoint.rs`: `Trust`, `ServicePin`, `classify(base_url, resolver)`, `pin(base_url, trust, allow_private, resolver)`, `ServiceHost` (E8, `tokio::sync::OnceCell`-like with retry after failure; the check runs in its own task). Reuse the address predicates of `guarded_http`/`safe_http`; send through `guarded_http::send`. If `Checked` does not tell whether it is private, add one accessor there.
2. `http.rs`: `memory_request(MemoryRequest) -> Outcome`.
3. `settings_form.rs`: F1-F3 over `MemorySettingsField`.
4. `supermemory.rs`, `mnemoverse.rs`: `prepare`, `create`, the trait.
5. `mod.rs`: `LiveMemoryProvider` enum with one variant per service, `check_settings`, `classify_settings`, `prepare`, `open(connection, allow_private) -> Option<LiveMemoryProvider>`; later packages add their variant.
6. `memory_connections.rs`: `effective(pool, encryption_key, space_id) -> Result<Option<EffectiveConnection>, …>` with `EffectiveConnection { provider, settings, default_scope, version, sealed }` and `credentials(&self, key)`, so that R5's order is possible.

## Acceptance tests

Against a TCP server in the test process; names resolve through a test resolver.

1. Every refusal of E1-E6 with its text; DNS not asked for E1, E2 (literal) and loopback.
2. A name with a public and a private answer is refused; a public name over http is refused.
3. Saved public, now private → refused before any request and before credentials are opened; saved private, now public → refused.
4. The name resolves differently the second time: the second request still goes to the first address.
5. Two first calls at once: one lookup. First lookup fails: the next call looks up again.
6. 302: not followed, no second server contacted. 1 MiB + 1 → too large. A server that never answers → deadline.
7. The key appears in no error, log line or `Debug` output, also when the server sends it back in a 400.
8. Private endpoint with the setting off: `open` gives none and the server saw no request.
9. Form checks: one test per branch of F2, and F3 over all five descriptors.
10. Supermemory: the cases of `supermemory-memory-provider.test.ts`: both probes, tags, ranking with duplicates, partial failure, save to two tags with one failing, forget with a copy in the second tag, a repeated forget, purge with 404 and 403.
11. Mnemoverse: the cases of `mnemoverse-memory-provider.test.ts`: every `stored` answer, foreign domain, superseded item, long id, 404 at forget.
12. R1-R4 in `pg_memory_connections.rs`: own row wins; owner order; role text `member,owner`; two account records (newest wins); damaged record; legacy key; version changes with credentials and not with a new record id.

## Traps

- `role` contains "owner" as a list item. `coowner` is not an owner: use `space_owner_role_sql!`.
- Lengths in "characters" are UTF-16 units in TS; use `context::utf16_len` and `slice_utf16` for S8 and V3.
- `JSON.stringify` of the version arrays has no spaces. The version is hashed and compared with stored jobs, so a space changes everything.
- Do not reuse `is_cloud_origin` for ports: `https://api.supermemory.ai:443/x` has the hosted origin. Compare parsed origins.
- `fetch_safe_http_request` uses its own deadline; the caller's signal must still end it (`tokio::select!`).

## Open points

- TS appends the transport's own error text to "is unreachable". Rust appends the fixed text of `SafeHttpError`; nothing depends on the rest.
