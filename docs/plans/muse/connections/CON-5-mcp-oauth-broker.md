# CON-5 · Signing in to a remote MCP server (OAuth library, no procedure)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1 (secret rows, server access, `oauth::material`, `oauth::default_clients`), CON-3 (guarded HTTP, `AuthProvider`) |
| Grade | C — tokens and client secrets |
| Size | about 1,500 new lines without tests |
| Files you may create or edit | `crates/adapters/src/mcp/oauth/{wire,provider,broker,errors,material_secrets}.rs`, in `oauth/mod.rs` the five `mod` lines, `crates/db/src/mcp_oauth_material.rs`, `crates/adapters/tests/pg_mcp_oauth.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod mcp_oauth_material;` |

## Scope

Rakazo as OAuth **client** of an MCP server: finding the authorization server, registering, PKCE, the start and end of a sign-in, renewing a token so that API and worker never spend the same refresh token twice, disconnecting, the choice of a default client, the list of values that must be hidden.

Not here: the procedures, cards and events (CON-6), adding a server (CON-6), editing credentials (CON-8), sessions with a server (CON-7), Rakazo as OAuth **server** for its own endpoint (CON-19, CON-29 to CON-32; `crates/auth/src/mcp_oauth.rs` belongs to them, do not touch it).

## Today in Rust

Nothing of this exists. `bins/api/src/rpc_mcp2.rs` invents sign-in results in memory. Reuse: `rakazo_auth::secret_seal::{seal_secret, open_secret}`, the secret helpers, `OAuthMaterial`, `summarize` and `DefaultClientSource` of CON-1, `mcp::guarded_http` of CON-3.

## Tables

- `secrets` (kind `"mcp"`): `ciphertext` seals this JSON with the row's `id` as record id. Keys, all optional, unknown keys are kept on a rewrite: `secret`, `args[]`, `env{}`, `files{}`, `headers{}`, `oauthClient{client_id, client_secret, scope, authorization_params, authorization_server}`, `oauth{…}`, `oauthGeneration` (number). Each write is a **new** row; the old one is deleted in the same transaction.
- `oauth` holds `tokens{access_token, refresh_token, expires_in, scope, token_type, id_token}`, `obtainedAt` (ms), `redirectUri`, `codeVerifier`, `clientInformation{…}`, `discoveryState{authorizationServerUrl, authorizationServerMetadata, resourceMetadata, resourceMetadataUrl}`. TS reads and writes the same JSON, so the spelling is fixed.
- `mcp_oauth_sessions`: `id` (= the `state` value), `spaceId`, `userId`, `serverId`, `endpoint`, `redirectUri`, `oauthCiphertext`, `botId?`, `createdAt`. `oauthCiphertext` seals the material above plus `approvalCard`, record id = the session id. Rows go with the space and the server.
- `mcp_servers`: `endpoint?`, `secretId?`, `revision`, `enabled`.
- `integration_provider_configs`, row `mcp-oauth-default-clients`: `ciphertext`, record id `integration-provider:mcp-oauth-default-clients`.

## Behaviour

TS file is `packages/adapters/src/mcp/mcp-oauth.ts` unless named.

### Finding and registering

| Id | Rule | TS |
|---|---|---|
| D1 | Protected-resource metadata: GET `/.well-known/oauth-protected-resource<path>` on the server's origin; on 4xx the same without the path; a `resource_metadata` address from a 401 answer comes first. Header `mcp-protocol-version`. | SDK; 808-824 |
| D2 | Authorization-server metadata for issuer with path `/p`: `/.well-known/oauth-authorization-server/p`, `/.well-known/openid-configuration/p`, `/p/.well-known/openid-configuration`; without a path the first two. 4xx → next; 5xx → error; none → endpoints `/authorize`, `/token`, `/register` on the issuer's origin. Without protected-resource metadata the issuer is the server's origin. The metadata must answer `response_types_supported` with `code` and, if it lists challenge methods, `S256`. | SDK |
| D3 | Every OAuth request uses the URL rules and the origin fallback of CON-3 (A, H6). The fallback is **off** when a default client lists this server and the user has no client of their own. | 721-733, 1235-1262 |
| D4 | `resource` is sent only if the published value is a valid HTTPS address (or loopback/private as configured); otherwise it is left out of the decision and the SDK rule applies: the server address, when the published resource covers it. | 239-254, 597-599 |
| D5 | A registration document has exactly: `redirect_uris` [one], `client_name` `Rakazo`, `grant_types` [authorization_code, refresh_token], `response_types` [code], `application_type` `native` for localhost/127.0.0.1 else `web`, `scope` if configured, and `token_endpoint_auth_method` by D6. | 365-386 |
| D6 | Method: the first of `none`, `client_secret_post`, `client_secret_basic` the server lists; nothing listed → field left out; only others listed → `Incompatible auth server: does not support dynamic client registration with a client-authentication method this client can perform; it accepts only <a, b>`. | 285-317, mcp-server-health.ts (constant) |
| D7 | Which client is used: the configured one (`oauthClient`) → the registered one of this sign-in → the deployment default. The order never changes for a sign-in that is under way. | 148-167 |
| D8 | A configured client is bound to the first authorization server it is used with (`authorization_server`, normalised URL). Another server → BAD_REQUEST `MCP OAuth authorization server differs from the one this client was first used with; reconfigure the server's OAuth client`. | 128-145, 409-424; mcp-oauth-errors.ts:6-15 |
| D9 | A default client is never written into a user's material. | 435-441 |
| D10 | `inspect(endpoint)` answers whether a client must be entered, within 5 s; every failure → `{client_required:false, authorization_server:none}`. Required = no `registration_endpoint`, or only unusable methods. | 1091-1154 |

### Starting

| Id | Rule | TS |
|---|---|---|
| B1 | The server must be usable by the caller (CON-1 `server_usable_in`) and enabled, and have an endpoint or a bound issuer; otherwise `MCP server endpoint is required for OAuth`. | 1204-1216 |
| B2 | Sessions older than 10 min are deleted first, in all spaces. Then 100 open sessions of this person in this space → `Too many pending MCP authorization attempts; wait and try again`. | 673-674, 1217-1232, 1529-1539 |
| B3 | State = session id = prefix (`mobile-`, `exact-`, or none) + random UUID. | 1233, contracts/src/integrations/mcp-oauth-return.ts:12-23 |
| B4 | Remote server: connect as an MCP client within 15 s with the stored headers; a 401 starts the sign-in. If the connect succeeds and no token is held, the sign-in starts only when the server publishes an authorization server. Nothing published → result `authorization_not_requested`; a token is held → `already_connected`. | 808-825, 860-880, 1308-1313 |
| B5 | Local server: no request to a server; the sign-in runs at the bound issuer, without `resource`. Already connected only with a token that is not past its expiry after one renewal try. | 837-856, 1272-1280 |
| B6 | The address to open: at most 8,192 characters before and after extras. Extras: the client's `authorization_params`; for a configured client without them the issuer default (Google: `access_type=offline&prompt=consent`). An extra never replaces a parameter already there. | 550-587, core/src/integrations/mcp-oauth-issuers.ts:23-59 |
| B7 | `offline_access` is added when a scope is asked for, the issuer lists it and it is missing. No scope → nothing is added. | 265-277 |
| B8 | A refusal of the redirect address (`invalid_redirect_uri`) is tried once more with `http://127.0.0.1:53682/callback`, only if the caller can read it, no configured or default client is in use and that address was not already used. | 1293-1307, 682 |
| B9 | A server that cannot register a client → error `McpOAuthClientRequired` (BAD_REQUEST, code `MCP_OAUTH_CLIENT_REQUIRED`) with the revision used and the issuer. | 1281-1292, mcp-oauth-errors.ts:17-27 |
| B10 | A start never deletes a working token. A saved discovery is dropped before the start when D3's "off" applies. | 1241-1254 |
| B11 | The session row is written only when there is an address to open; it holds the material **after** discovery and registration, with the code verifier. | 1314-1338 |

### Finishing

| Id | Rule | TS |
|---|---|---|
| E1 | `state` ≠ session id, no row for (id, space, person) younger than 10 min, server gone or disabled, or a local server whose session did not start at its issuer → `MCP OAuth session is invalid or expired`. | 1376-1420 |
| E2 | The caller's own check runs before the row is used up. Then the row is deleted; not exactly one deleted → E1's message. A failed exchange does not bring it back. | 1446-1458 |
| E3 | Before the exchange the binding stored now replaces the one of the session, if it is the same client. | 1459-1468, 429-434 |
| E4 | The exchange goes to the token endpoint of the saved discovery with code, verifier and the saved redirect address. No stored header of the server is sent. | 1469-1496 |
| E5 | The write is refused when the server's address changed: `MCP server endpoint changed during authorization; reconnect this server`; when its client changed: `MCP OAuth client changed during authorization; reconnect this server`. | 1428-1439, 1799-1805, 1904-1907 |
| E6 | Recording: in one transaction, first the caller's `allow_server` (Space policy), then the material lock; the stored `oauthGeneration` must equal the one at the start, else E1's message; then `revision + 1`. | 1498-1525 |

### Keeping and renewing

| Id | Rule | TS |
|---|---|---|
| K1 | A token counts as expired 60 s before `obtainedAt + expires_in`; only a grant with a refresh token is renewed. | 218, 224-237 |
| K2 | Renewal runs under the material lock: read the stored grant; if its refresh token differs from the held one and is not expired, take it and send nothing; otherwise send one request (15 s). | 1655-1710, locks/refresh-lock.ts:3-29 |
| K3 | Only `invalid_grant` drops the grant. Every other failure keeps it. If the client that signed the grant was a default an admin removed, and the saved defaults were readable, that counts as `invalid_grant`. | 1711-1716, 975-980 |
| K4 | An answer without a new refresh token keeps the old one. | SDK |
| K5 | If the commit fails after a successful renewal, the new grant is written again without the lock's transaction, unless a newer sign-in or a disconnect has landed. | 1731-1754 |
| K6 | One process sends one renewal at a time per provider object; concurrent callers wait for it. | 516-521 |
| K7 | Before a request: renew if expired; a failed renewal is logged as `MCP token renewal failed (<code>)` and the old token is used. `strict` callers get the error. | 447-472 |
| K8 | After a 401/403 the transport's renewal is answered from K2. A failure other than `invalid_grant` is told to the transport as `temporarily_unavailable`, so it does not drop the grant. | 479-499 |
| K9 | A token refused before its expiry: renew; if the same token is still held, drop it, unless the store got a newer one; nothing usable → `MCP authorization expired. Reconnect this server in MCP settings.` | 505-513, mcp-oauth-errors.ts:53-59 |
| K10 | A run never opens a sign-in: it drops the dead token and answers K9's text. | 550-556 |

### Writing the material

| Id | Rule | TS |
|---|---|---|
| W1 | Read snapshot → build the new material → in a transaction take the lock, read again; address, secret id or ciphertext changed → start over, at most 5 times, then `MCP credentials changed during authorization; retry`. | 1772-1891, 1931-1982 |
| W2 | Only `oauth`, the generation and a first binding come from the writer; everything else is the stored value. | 1794-1853 |
| W3 | A writer whose generation is older never brings tokens back: the stored state stays whole. | 1810-1843 |
| W4 | A writer that does not bring new tokens keeps a grant another process stored meanwhile. | 1826-1842 |
| W5 | The stored generation is never lowered. Disconnect raises it by one from the value read in that attempt, also when nothing was stored. | 1845-1853 |
| W6 | Nothing left (no credential and no generation) → `secretId` null. The old secret row is deleted in the same transaction. | 1854-1855, 1972-1981 |
| W7 | The owner of the new secret row is the owner of the server (CON-1 `server_secret_owner`). | 1963-1971 |
| W8 | A material that cannot be opened reads as empty; a secret store that is down is an error. | 1984-1992 |

### Disconnect and texts

| Id | Rule | TS |
|---|---|---|
| X1 | Disconnect deletes this person's open sessions for the server in this space, removes `oauth`, raises the generation, `revision + 1`, returns the revision; unknown server → nothing. The configured client stays. | 1547-1590 |
| X3 | Error text: our own network errors are shown after `sanitize_connector_error`; unreachable host → SERVICE_UNAVAILABLE, otherwise BAD_REQUEST. A structured answer reads `Could not start MCP OAuth: HTTP <status> <code>: <description ≤ 300>` (or `Could not complete MCP OAuth: …`) and only if it belongs to the last failure. Anything else shows the first part alone; the details go to the log. | 775-797, 895-946 |
| X4 | Error bodies are read up to 24,000 bytes / 8,000 characters; `error` must match `[\w.-]{1,64}`. | 890-924 |
| X5 | Failure to save is `Could not save MCP OAuth state` (an internal error), never blamed on the server. | 635-653 |

### Values to hide (`mcp-oauth-secrets.ts`)

| Id | Rule | TS |
|---|---|---|
| V1 | `material_secrets`: static secret, both tokens, both client secrets, headers, environment, files without references; a `Bearer x`/`Basic x` value also counts as `x`. Each rule of the file's name tests is ported, with the list of ordinary words that are never secrets. | 5-42, 202-292 |
| V2 | `launch_arg_secrets`: flags, assignments, headers, addresses in start arguments, exactly by the file's rules. | 45-187 |

## Transactions and order

- `pg_advisory_xact_lock(hashtext('mcp-oauth-material'), hashtext(<serverId>))`, the two-argument form: TS takes the same lock (packages/adapters/src/locks/advisory-lock.ts:12-21).
- K2 and E6 open a transaction with `SET LOCAL lock_timeout = '10000ms'`; the whole transaction ends after 60 s.
- **Exception to the common rules:** in K2 the request to the token endpoint happens inside the open transaction. A refresh token works once; the lock is what keeps the other server from sending it again. It is the only such place in this package; the request is limited to 15 s and the address, client and default are resolved before the transaction starts. No other lock is held.
- Order: Space policy (shared) → material lock → secret row `FOR UPDATE`. Never the other way.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant` for sessions, servers and secrets of one space. Row security separates spaces, not people: every statement names `userId` too. The secret of an organization server is visible to its members only through the organization policy; the role check stays in the code.
- A new secret is inserted before `mcp_servers.secretId` points at it, the old one deleted after. `secrets_scope_check`: person (with the space) or organization, never both.
- A sign-in session goes with its server and space by foreign key. Its age is compared in SQL with `statement_timestamp()`.
- Renewal in K2 for a server whose home is another space of the person: its secret is invisible in the tenant context, so K2 is a `rakazo_db::system_tx` with server id and owner in every statement.
- Restricted login test: K2 for a server of this space, of another space of the person, and of the organization.

## Build steps

1. `errors.rs`, then `material_secrets.rs` with its tests.
2. The default-client rules are CON-1 F1–F3; call `default_client_for(material, clients, endpoint)`.
3. `crates/db/src/mcp_oauth_material.rs`: `snapshot(tx, server_id, actor, expected_endpoint)`, `commit(tx, …) -> Option<i32>`, `lock_material(tx, server_id)`, sessions `insert/take/count/sweep/delete_for_server`.
4. `wire.rs`: metadata, registration, authorization address, code exchange, refresh; client authentication as the SDK picks it: `client_secret_basic` when listed and a secret exists, then `_post`, then `none`.
5. `provider.rs`: `StoredProvider` implementing `AuthProvider` of CON-3.
6. `broker.rs`: `McpOAuthBroker { begin, complete, disconnect, summary_for, provider_for, inspect }`. Do **not** port the in-process map `pending`: the session row holds the same facts, also after a restart.

## Acceptance tests

Must exist and fail before the run starts: 4, 5, 8, 9, 10, 12. Fixture: a local authorization server in the test with counters per endpoint, plus PostgreSQL.

1. Discovery in the order of D1/D2 with and without a path; the published metadata wins. (D1, D2)
2. Registration body for each case of D6, exact message for an unusable list. (D5, D6)
3. A default client for this server is used, its id is not in the stored material, and the fallback of D3 is off. (D3, D7, D9)
4. A configured client used with a second issuer gets D8's text, and that issuer's token endpoint received nothing. (D8)
5. Full sign-in: begin, restart of the process, complete; the row is gone, `revision` + 1, summary `connected`. (B3, B4, B11, E1–E6)
6. Server that asks for nothing and publishes nothing → `authorization_not_requested`; with a token → `already_connected`. (B4)
7. 100 open sessions refuse the next; older than 10 min are gone. (B2)
8. Completing twice, with another person, in another space, after a disconnect, after an address change: each refused with its text, no token stored. (E1, E2, E5, W3)
9. Two providers with separate pools renew at once: the token endpoint saw **one** refresh, both hold the same grant. (K2, K6)
10. `invalid_grant` drops the grant; 503, timeout and bad JSON keep it. (K3, K8)
11. A commit that fails after the renewal stores the new grant on the second try. (K5)
12. A renewal that finishes after a disconnect leaves the server disconnected. (W3, W5)
13. Two disconnects in a row raise the generation twice. (W5)
14. Local server: sign-in at the issuer without `resource`; expired grant without refresh token starts a new sign-in. (B5)
15. Redirect refused → loopback once; not with a configured client. (B8)
16. Extras and `offline_access`: one case each, plus an extra named `state` that is refused by the parser. (B6, B7)
17. Error texts: structured, unstructured, unreachable; no token, secret or raw body in text or log. (X3–X5)
18. A row written by Rust is read by a JSON fixture of TS and the other way round, unknown keys stay. (Tables)
19. The name rules of V1 and V2, table-driven from `mcp-oauth-secrets` tests in TS.

## Traps

- `expires_in` may arrive as text; the SDK reads it as a number. Accept both, write a number.
- `new URL(x).href` adds the `/` after a bare origin; compare normalised values on both sides, never text.
- The session ciphertext uses the session id as record id, the secret row uses its own id.
- `saveCodeVerifier` and discovery are also written to the server's secret during `begin` (589-602). Keep that: TS may finish a sign-in that Rust started.

## Open points

- D2 and the choice of client authentication come from the SDK 1.32 and have no TS line in the checkout.
