# MEM-6 · Live memory service: Serenity

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-4, CON-3 (the MCP client `McpSession`, its redaction and endpoint policy) |
| Grade | **B** |
| Size | a library, no procedure; about 600 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/memory/serenity.rs`, `crates/adapters/src/memory/serenity_rank.rs`; edit `crates/adapters/src/memory/mod.rs` (one variant and its dispatch) |
| Shared lines | none |

## Scope

The provider that keeps facts in a Serenity brain over the Model Context Protocol: classify and check the endpoint, recall, save, forget.

## Today in Rust

`crates/adapters/src/memory_providers.rs`: `normalize_serenity_endpoint` (1239), `sanitize_serenity_brain_label`, `serenity_bot_entity`, `serenity_space_entity`, `serenity_recall_entities`, `serenity_save_entity`, `serenity_remember_operation_key`, and three request builders that send plain JSON-RPC. Reuse the name functions after checking them against the lines below. Do not use the three builders: the session of CON-3 replaces them.

## Tables

None.

## Behaviour

Files are in `/home/michel/projects/rakazo/packages/adapters/src/providers/memory/serenity/`: SC = `serenity-client.ts`, SP = `serenity-memory-provider.ts`.

| Id | Rule | TS |
|---|---|---|
| Y1 | Endpoint: "Serenity endpoint is required.", "Serenity endpoint must be a valid HTTP(S) URL.", "Serenity endpoint must use HTTP(S) without credentials, a query, or a fragment." Trailing slashes go, `/mcp` is appended unless the path ends in it. A metadata address: "Serenity endpoint targets a blocked address." Plain http only for localhost, 127.0.0.0/8, `::1`: "Serenity HTTP endpoints are limited to loopback (localhost / 127.0.0.1 / ::1); use HTTPS for LAN or public hosts." | SC 66-98, 138-152 |
| Y2 | Trust: loopback, reserved local names, non-public literals and any http are private. Other names are resolved: none → "Serenity endpoint did not resolve to an address."; a metadata address → Y1's text; any non-public address → private; else public. | SC 105-136 |
| Y3 | Saved settings: `endpoint` (normalised), `allowWrites` `"true"` or `"false"` (accepts 1 and 0, default false, else `expected boolean setting, got "<v>"`), `endpointTrust: "private"` only when private, `brainLabel` when not blank. **Absent trust means public here**, the opposite of MEM-4 E7. | SP 43-69, 86-135 |
| Y4 | Token: "token is required", "token must contain at least 8 characters". | SP 37-41, 59-60 |
| Y5 | A private endpoint needs the operator's setting, checked before the first request with the token. Saved trust `private`, or an endpoint Y2 calls private without DNS, needs it too. | SP 71-80, 105-113 |
| Y6 | Each operation opens its own MCP session, with 15 s for everything, and ends it (DELETE at most 2 s). Redirects: "Serenity MCP redirects are not permitted; configure the final URL." Status 429: `Serenity rate limit reached; retry after <n>s.` (or the date as sent), without the header "Serenity rate limit reached; retry shortly." | SC 26-27, 203-215, 286-294, 315-372 |
| Y7 | A request to a private name goes to the addresses that were checked; all must be non-public at that moment, else "Serenity endpoint no longer resolves to a private address." Public ones use the public-only path. | SC 222-246, 261-275 |
| Y8 | The token is removed from every answer and every error (redaction of CON-3) before it leaves this module. | SC 355, 406, 452 |
| Y9 | Check: the tool list has `recall`; with writes allowed also `remember` and `forget`: `Serenity MCP is missing the "<tool>" tool.` All failures start with `Serenity is unreachable: `. | SC 374-409 |
| Y10 | An answer is `structuredContent` if it is an object, else the first text part, parsed as JSON when possible. A tool error becomes `<message> (<error>) <suggestion> Resets at <reset_at>.` from the parts present, else the fallback text. | SC 154-201 |
| Y11 | Recall: for each entity (shared: `rakazo-space/…` first, then `rakazo-bot/…`) tool `recall` with `{limit: 100, entity}` and no query. Facts without text or id are dropped; the same id counts once. All entities failed: errors joined by `; `. | SP 172-180, 265-304; SC 416-455, 587-615 |
| Y12 | Order: each fact scores the share, by inverse frequency, of its distinct words that the query has: weight of a word = ln((number of facts + 1) / facts with the word); score = weight of the matched words / weight of all, 0 when that is 0. Words are lowercase word-like segments of the first 10,000 characters. Stable sort by score, newest first on ties, cut to the limit. | SP 203-241, 305 |
| Y13 | Save: history is success without a request. Writes off: "Serenity writes are disabled for this Space. Enable writing in Memory settings to save durable facts." One fact to one entity: the space's when shared, else the bot's. | SP 308-340 |
| Y14 | `remember` with `{fact, provenance, entity, operation_key}`; provenance `rakazo space:<space> bot:<bot>` cut to 500; key `rakazo:` + first 48 hex digits of SHA-256 over `<run id or operation id>\n<entity>\n<fact>`. "fact is required"; over 4,096 bytes "fact exceeds 4096 bytes; save a shorter fact". The answer must have text `id` and `status`: "Serenity remember returned an unexpected payload". | SP 194-201, 329-339; SC 457-526 |
| Y15 | Forget: writes off: "Serenity writes are disabled for this Space. Enable writing in Memory settings to forget facts."; foreign entity: "That memory belongs to another bot or Space."; "id is required". The id must be among the facts Y11's tool lists for the allowed entities; otherwise "No memory with that id was found in this bot's recall results." or, when a listing failed, `Could not confirm this memory belongs to this bot: <errors>`. Then tool `forget` with `{id, reason?}`; the answer needs text `id` and boolean `expired`. | SP 350-401; SC 528-585 |
| Y16 | Purge does nothing. No connection identity. | SP 342-348 |

## Access

None here. Y15's check stays even if the caller has checked: the service deletes any id in the brain.

## Transactions and order

No database. Nothing is repeated here; Y14's key makes a repeated save harmless.

## Build steps

1. `serenity_rank.rs`: Y12 as a pure function. Word split: runs of letters, marks, digits and inner apostrophes; each Han, Hiragana, Katakana or Thai letter run is cut into single characters. This is an approximation of the TS word segmenter; say so in a comment.
2. `serenity.rs`: Y1-Y5 with the resolver of MEM-4, then `with_session` around `McpSession::connect_remote`, then the four operations.
3. The variant in `mod.rs`.

## Acceptance tests

Against the MCP test server of CON-3, from `serenity-client.test.ts` and `serenity-memory-provider.test.ts`.

1. Every text of Y1; `https://x/mcp/`, `https://x`, `https://x/a` are normalised.
2. Trust of loopback, LAN literal, LAN name, public name, mixed answer, metadata answer; the setting off: no request reached the server.
3. Saved settings for each, with and without writes and label.
4. Check without `remember`, with and without writes.
5. 429 with seconds, a date and no header; 302; a hanging server ends after 15 s of test time and the session is ended.
6. The server sends the token back in a result and in an error: it is `[redacted]` in both.
7. Recall: two entities, one failing; ranking with a word all facts share; ties keep the server's order; limit.
8. Save: writes off, shared and isolated, the same run twice sends the same key, limits.
9. Forget: foreign entity, id of another bot, listing fails, success.

## Traps

- An explicit `allowWrites` in stored settings may be missing in old rows: that means off.
- Two labels that look alike after cleaning stay apart by the 8-digit digest of the lowercase original (SP 150-158).
- 429 is not a lost session: CON-3's replay (its rule C2) must not apply to it.

## Open points

None.
