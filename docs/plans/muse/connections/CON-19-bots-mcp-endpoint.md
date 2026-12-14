# CON-19 · The bots' own MCP endpoint, and the list of connected MCP clients

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-29 (keys, config), CON-31 (client lookup) |
| Grade | C — another program acts as the person |
| Size | about 1,150 new lines without tests |
| Files you may create or edit | `bins/api/src/mcp_oauth/{access,dpop,challenge}.rs`, `bins/api/src/bot_mcp/{mod,protocol,tools}.rs`, `bins/api/src/public_api.rs`, `bins/api/src/mcp_clients_pg.rs`, `crates/db/src/mcp_oauth_grants.rs`, `crates/db/src/public_tasks.rs` (only the viewer, see G5), `bins/api/tests/{bots_mcp_endpoint,mcp_clients}.rs` |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`, `bins/api/src/mcp_oauth/mod.rs`: modules · `bins/api/src/app.rs`: mount `/api/mcp` · `bins/api/src/rpc_mcp2.rs` `mcp_clients_list`, `mcp_clients_disconnect`: PostgreSQL branch |

## Scope

`ANY /api/mcp`; procedures `mcpClients/list`, `mcpClients/disconnect`; the DPoP proof check that CON-32 reuses.

## Today in Rust

- `bins/api/src/public_api.rs` already does the work of the tools: `PublicApiState::authenticate`, `list_bots`, `resolve_bot`, `create_task`, `send_to_task`, `wait_for_task`, `presented_api_key`, `KeyCaller`, `FollowGuard`. **Call these functions, do not write a second path to a task.** Change `KeyCaller` only as G1 says.
- `crates/auth/src/mcp_oauth.rs`: `validate_access_token_claims`, `mcp_rate_limit_key`, `mcp_fixed_window_retry_after_seconds`.
- `bins/api/src/auth_store_pg.rs` `reserve_verification` writes the same reservation as TS.
- The two procedures answer from sample data.

## Tables

`oauthConsent`, `oauthClient`, `oauthAccessToken`, `oauthRefreshToken`, `session`, `user`, `"rateLimit"`, `verification` (reservations).

## Contract

```rust
pub struct McpGrant { pub user_id: String, pub email: String, pub client_id: String, session_id: String, consent_id: String }
impl McpOAuth {
    pub async fn authenticate(&self, req: &RequestParts) -> Result<McpGrant, AccessFailure>;
    pub async fn still_active(&self, g: &McpGrant) -> Result<Option<String>, OAuthFailure>;   // email
    pub async fn request_retry_after(&self, g: &McpGrant) -> Result<u64, OAuthFailure>;       // 0 = go on
}
// dpop.rs
pub struct ProofCheck<'a> { pub proof: &'a str, pub method: &'a str, pub url: &'a str, pub access_token: Option<&'a str>, pub expected_jkt: Option<&'a str> }
pub struct CheckedProof { pub jkt: String, pub replay_key: String, pub expires_at_ms: i64 }
pub fn check_proof(p: &ProofCheck<'_>, now_s: i64) -> Result<CheckedProof, String>;           // Err = text
pub async fn reserve_proof(store: &PgAuthStore, p: &CheckedProof, now_ms: i64) -> PgAuthResult<bool>;
```

## Behaviour

`E` = apps/api/src/bot-access/mcp-route.ts, `T` = …/bot-access.tool-definition.ts, `B` = …/bot-access.ts, `K` = …/api-key-routes.ts, `M` = packages/auth/src/mcp-oauth.ts. Libraries: `V` = `@better-auth/core` 1.7.30 `dist/oauth2/verify.mjs`, `D` = same `dpop.mjs`, `R` = oauth-provider 1.7.30 `dist/resource-challenge-Dk_QUbbx.mjs`, `S` = `@modelcontextprotocol/sdk` 1.32.2 `dist/esm/server/webStandardStreamableHttp.js`, `Y` = same `server/mcp.js`.

### Request

| Id | Rule | TS |
|---|---|---|
| E1 | Body over 1 MiB → 413 `{"error":"Request body is too large."}`, before sign-in. | E:19, 97; apps/api/src/http/request-body-limit.ts:9-33 |
| E2 | Sign-in by token (OAuth) if the feature is on (CON-29 K0), the presented key does not start with the API key prefix, and there is an `authorization` header or no `x-api-key`. Else by API key. | E:98-107 |
| E3 | Token refused → status and headers of C1–C4, body `{"jsonrpc":"2.0","error":{"code":-32001,"message":<text>},"id":null}`. | E:108-116 |
| E4 | Key refused → status of the refusal, same body form; 401 adds `www-authenticate: Bearer realm="rakazo"`; `retry-after` if there is one. | E:117-129 |
| E5 | After sign-in: any method but POST → 405, code -32000 `Method not allowed`, `allow: POST`. | E:130-135 |
| E6 | Then, for a token: G6. Over the limit → 429, code -32001 `Too many requests for this MCP client`, `retry-after`. | E:136-148 |

### Token

| Id | Rule | TS |
|---|---|---|
| A1 | Header `^([A-Za-z][…token characters…]*)\s+(.+)$`. None → text `missing authorization header`, **no** error code. Scheme other than Bearer/DPoP (any case) → `invalid_token` `authorization scheme must be Bearer or DPoP`. | V:419-425; D:73-96 |
| A2 | The token is a compact JWT with `typ` `at+jwt`, `alg` `EdDSA` and a `kid` of a live row in `jwks`. Keys are cached 5 minutes; an unknown `kid` reads the table again, at most once in 30 s. | V:36-52, 201-273 |
| A3 | Signature, `iss`, `aud` (text or list, must contain the resource), and the claims `exp sub azp sid rakazo_mcp_consent` present. Expired → `token expired`; else → `invalid access token`; not a JWT at all → `no token payload`. All `invalid_token`. Then `validate_access_token_claims`. | M:171-186; V:274-331 |
| A4 | `scope` not a text, empty, or with an empty or bad word → `access token scope claim is invalid` (`invalid_token`). `mcp:use` missing → **403** `insufficient_scope` `access token is missing required scope: mcp:use`. | V:350-378 |
| A5 | Token with `cnf.jkt`: scheme must be DPoP, else `DPoP-bound access token requires the DPoP authorization scheme` (`invalid_token`); no `dpop` header → `DPoP proof header is required` (`invalid_dpop_proof`); then D-rules with the method of the request, the address = **the configured resource** (not the address of the request), the token, and the key. Token without it but scheme DPoP → `DPoP authorization requires a DPoP-bound access token`. | V:426-441; D:236-258; M:172 |

### DPoP proof

| Id | Rule | TS |
|---|---|---|
| D1 | Texts in this order, all `invalid_dpop_proof`: three parts, else `DPoP proof must be a compact JWT`; `typ` → `DPoP proof typ must be "dpop+jwt"`; alg none, missing or HS* → `DPoP proof must use an asymmetric JWS algorithm`; not `EdDSA ES256 PS256 RS256` → `DPoP proof uses an unsupported JWS algorithm`; no `jwk` object → `DPoP proof header must include a public jwk`; `oct` → `DPoP proof jwk must be asymmetric`; a private member → `DPoP proof jwk must not contain private key material`; signature → `DPoP proof signature is invalid`. | D:135-170 |
| D2 | `htm`, `htu`, `jti` non-empty texts and `iat` a number, else `DPoP proof must include htm, htu, jti, and iat claims`; `jti` over 512 → `DPoP proof jti is too large`; method (any case) → `DPoP proof htm does not match the request method`; `htu` as origin + path (query dropped, fragment → `DPoP proof htu must not contain a fragment`) → `DPoP proof htu does not match the request URL`; `iat` more than 5 s ahead or more than 300 s old → `DPoP proof iat is outside the accepted window`. | D:100-104, 173-187 |
| D3 | With a token: `ath` missing → `DPoP proof must include an ath claim`; `ath` ≠ base64url SHA-256 of the token → `DPoP proof ath does not match the access token`. Key: the JWK thumbprint (SHA-256, required members in alphabetical order) ≠ expected → `DPoP proof key does not match the bound token`. | D:105-116, 189-194 |
| D4 | Replay key = base64url SHA-256 of `jkt\nHTM\nhtu\njti`; reserve identifier `dpop-proof:<key>` with the key as value until `iat` + 301 s. Taken → `DPoP proof jti has already been used`. This is the **last** check. | D:144-151, 196-215, 55-66 |

### Refusal headers

| Id | Rule | TS |
|---|---|---|
| C1 | Without an error code: 401, `WWW-Authenticate: Bearer resource_metadata="<web origin>/.well-known/oauth-protected-resource/api/mcp", scope="mcp:use"`. | R:1091-1241 |
| C2 | `invalid_token`, scheme Bearer: `Bearer error="invalid_token", error_description="<text>", resource_metadata="…", scope="mcp:use"`. | R:1091-1241 |
| C3 | Request with scheme DPoP, or `invalid_dpop_proof`: `DPoP error="…", error_description="…", algs="EdDSA ES256 PS256 RS256"`. | R:1091-1241 |
| C4 | `insufficient_scope`: 403, `Bearer error="insufficient_scope", scope="mcp:use", resource_metadata="…", error_description="…"`. | R:1091-1241 |
| C5 | All add `Access-Control-Expose-Headers: WWW-Authenticate`. In a description `"` becomes `'`, any other character outside printable ASCII or `\` a space. | R:1091-1241 |

### Grant

| Id | Rule | TS |
|---|---|---|
| G1 | Extend `KeyCaller` by an optional `McpGrant`. Its `key_id` for counting open waits is the JSON text `[userId,clientId]`; `persisted_key` stays false. Callbacks are not offered to it: `Task callbacks require an API key` (400). | B:33-34, 92-97, 290-296 |
| G2 | Active grant: one query — session with id `sid` and user `sub`, not expired; user not deactivated; a consent with id = claim, the same user and client, `resources` contains the resource and `scopes` contains `mcp:use`; client `disabled` false or null. No row → text `MCP sign-in required` without error code (C1). Email comes from this row. | M:199-224 |
| G3 | After sign-in the expiry of the token is **not** looked at again: an open wait goes on although the token ends. | M:197-198 |
| G4 | The wait ends when G2, the membership in the Space or the Space (paused) changes; then 401 `Access has expired` as the tool's error text. Checked with every poll of the task and once more at the end. | B:137-150, 404-417 |
| G5 | For G4 give `TaskViewer` a second optional grant beside `key_id`: `(session_id, consent_id, client_id, resource)`; `READ_TASK_SQL` answers `revoked` when G2 has no row. The same in `send_public_message` before the message is written. | — (Rust form of B:137-150) |
| G6 | Limit per person and client: as many requests per minute as an API key has (`requests_per_minute()`). One statement on `"rateLimit"`, key `mcp:<hex SHA-256 of the JSON text [userId,clientId]>`, `lastRequest` = start of the minute: insert count 1; on conflict set 1 if the stored minute is older, else +1; the update only if older or count < max. No row changed → refused, seconds to the end of the minute, rounded up. | M:136-159 |

### Protocol (no session, JSON answers)

| Id | Rule | TS |
|---|---|---|
| H1 | `accept` must contain both `application/json` and `text/event-stream`, else 406 -32000 `Not Acceptable: Client must accept both application/json and text/event-stream`. Media type not `application/json` → 415 -32000 `Unsupported Media Type: Content-Type must be application/json`. | S:463-479 |
| H2 | No JSON → 400 -32700 `Parse error: Invalid JSON`; a list over 100 → 400 -32600 `Invalid Request: Batch must not exceed 100 messages`; a member that is no JSON-RPC 2.0 message → 400 -32700 `Parse error: Invalid JSON-RPC message`. | S:486-521 |
| H3 | `initialize` together with other messages → 400 -32600 `Invalid Request: Only one initialization request is allowed`. Without `initialize`: a header `mcp-protocol-version` that is not one of H4 → 400 -32000 `Bad Request: Unsupported protocol version: <v> (supported versions: 2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05, 2024-10-07)`; missing is fine. | S:528-563, 774-782 |
| H4 | `initialize` → `{"protocolVersion": asked one if known else "2025-11-25", "capabilities":{"tools":{"listChanged":true}}, "serverInfo":{"name":"rakazo","version":"1.0.0"}}`. No `mcp-session-id` is sent. | S:528-549; E:60 |
| H5 | Only notifications or answers → 202 without a body. One request → its answer as an object; a list → a list of the answers. | S:571-608 |
| H6 | `ping` → `{}`. `tools/list` → H7. `tools/call` → W-rules. Anything else → -32601 `Method not found`. No request needs a former `initialize`. | S:571-608; Y:112-185 |
| H7 | Four tools in the order `list_bots`, `create_task`, `get_task`, `send_task_message`, each with `name`, `title`, `description`, `inputSchema`, `annotations` as in the cited lines, word for word. `inputSchema` as the library writes it: take it from the recorded file of test 8. | T:18-59; Y:125-158 |
| H8 | Unknown tool → result `{"content":[{"type":"text","text":"MCP error -32602: Tool <name> not found"}],"isError":true}`; bad arguments → same form, `MCP error -32602: Input validation error: Invalid arguments for tool <name>: <what is wrong>`. These are results, not JSON-RPC errors. | Y:159-200, 216-235 |

### Tools

| Id | Rule | TS |
|---|---|---|
| W1 | Arguments: `bot` trimmed 1–200; `message` trimmed 1 to the message limit of a chat; `task_id` trimmed 1–200; `wait_seconds` whole number 0–600, default 60. | T:4-16, 32-57 |
| W2 | Good answer: `content` one text with the JSON of the value, and `structuredContent` the same value. A refusal with a status under 500 that the caller can act on → its text with `isError: true`. Any other failure → JSON-RPC error -32603; log it, no detail in the answer. | E:43-56 |
| W3 | `list_bots` → `{"bots":[{"id","name","space":{"id","name"}}]}`. | E:65-69 |
| W4 | `create_task`, `send_task_message`: if `wait_seconds` is not 0, first check that a wait is free (`Too many open streams for this API key`), **before** the message is sent. Then send, then wait at most `wait_seconds`. The answer is the task as in `/api/v1/tasks`. | E:70-88; B:91-97 |
| W5 | `get_task`: read; settled → at once; else wait. | E:77-79; B:343-351, 399-417 |
| W6 | `wait_for_task` in Rust uses one fixed time; give it the wanted time as a parameter. The caller going away ends the wait, never the task. | B:399-413 |

### Connected clients

| Id | Rule | TS |
|---|---|---|
| L1 | `list`: consents of the person with `mcp:use`, newest `updatedAt` first, one per client. `{id: clientId, label}`: label = host (with port) of the client's first redirect address; no host → its scheme without the colon; not readable or none → null. | K:48-59; packages/contracts/src/bot-access/mcp-paths.ts:6-9 |
| L2 | `disconnect`: one transaction: delete the person's consents for the client; 0 → NOT_FOUND `MCP client connection not found`; then their refresh tokens, then their access tokens for it. Then the signal "account preferences changed" (ORG-1). `{ok:true}`. | K:60-72 |

## Access

A caller sees the bots `list_public_bots` gives for the person, nothing else. `mcpClients/*` need a signed-in person; they work on the person's own rows only.

## Transactions and order

E1 → E2 → sign-in (A1…A5, G2) → E5 → E6 → H1… . The proof is reserved before G2. No transaction spans a wait.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- The `oauth*`, `verification` and `rateLimit` tables have no row security: every statement names `clientId` and `userId`. Reading bots and tasks uses `Tenant` with the person and space of the credential.
- A deleted session leaves `sessionId` null in the token row (`SET NULL`). A token without `offline_access`, with an authorization code id and `sessionId` null therefore belongs to an ended session.
- Deleting a refresh token deletes its access tokens; deleting a client deletes tokens and consents.

## Build steps

1. `dpop.rs`, `challenge.rs` (pure). 2. `access.rs` with G2 and G6. 3. The grant in `KeyCaller` and the viewer. 4. `protocol.rs` (pure: message list → actions). 5. `tools.rs`. 6. Route. 7. The two procedures. 8. Tests.

## Acceptance tests

**Must exist before the run:** 1, 2, 4, 5, 6 and 10.

1. A-rules: good token; each text; a token signed by TS passes.
2. D-rules: each text; the same proof twice → second refused, also by another process on the same database.
3. C1–C5: each header compared as a whole text.
4. G2: expired session, deactivated person, consent deleted, client disabled, consent of another client → `MCP sign-in required` in each case.
5. G4: while a call waits, the client is disconnected → the call ends with `Access has expired`; the task goes on.
6. E2: API key by `authorization` and by `x-api-key`; a token; a wrong key while the feature is on → token path, C2.
7. G6: max requests pass, one more gets 429 with the seconds; two processes share the count; a new minute starts at 1.
8. H4, H7 compared with a file recorded from the TS server.
9. H1–H3, H5, H6, H8: each text; a batch of two calls; only a notification → 202.
10. W4: 20 open waits → the 21st `create_task` is refused and **no message** is in the chat; with `wait_seconds: 0` it passes.
11. W1: 0, 600, 601, 1.5; default 60 with a paused clock.
12. L1: two consents for one client → one entry; labels for https, loopback with port, `cursor://host/x`, `com.app:/cb`.
13. L2: another person's consent for the same client stays; an old refresh token is gone after a new consent.

## Traps

- E5 comes after sign-in: a GET without a token gets 401 with C1, that is how clients find the sign-in server.
- The address in a proof is checked against the configured resource; behind a proxy the request's own address differs.
- `Too many open streams…` must be checked before sending, or a refused call leaves a turn behind.
- `isError` results have HTTP status 200.

## Open points

- ES512 proofs are refused (CON-29).
- Rust also limits open waits per person (`MAX_OPEN_FOLLOWS_PER_USER`); TS does not. The limit stays.
