# CON-30 · Sign-in server for bots' MCP clients, part 3: authorize and consent

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-29, CON-31 |
| Grade | C — the person gives a program access |
| Size | about 900 new lines without tests |
| Files you may create or edit | `bins/api/src/mcp_oauth/{authorize,authorize_query,signed_query,consent,resource_policy}.rs`, `bins/api/src/mcp_consent_pg.rs`, `crates/db/src/mcp_oauth_consents.rs`, `bins/api/tests/mcp_oauth_authorize.rs` |
| Shared lines | `bins/api/src/mcp_oauth/mod.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: modules, one route · `bins/api/src/auth_rate_limit.rs` `route_rule`: the row of L1 · `bins/api/src/rpc_mcp2.rs` `mcp_consent`: PostgreSQL branch |

## Scope

`GET` and `POST /api/auth/oauth2/authorize`; procedure `mcpConsent`; the authorization code row.

## Today in Rust

`mcp_consent` in `rpc_mcp2.rs` answers with a sample code. `crates/contracts` has `McpConsentInput`. The web page `/mcp/connect` exists: it needs `sig` in its query, shows sign-in if needed, then calls `mcpConsent` with its whole query text and goes to the returned `url`.

## Tables

`oauthConsent`, `verification` (code), `session`, and through CON-31 the client.

## Contract

```rust
pub struct AuthorizeQuery { /* ordered (name, value) pairs + typed fields */ }
pub enum AuthorizeAnswer { Redirect(String) }          // 302 or {"redirect":true,"url":…}, see Z1
impl McpOAuth {
    pub async fn authorize(&self, q: AuthorizeQuery, session: Option<&SessionRow>) -> Result<AuthorizeAnswer, OAuthFailure>;
    pub async fn answer_consent(&self, session: &SessionRow, accept: bool, query: &str) -> Result<String, OAuthFailure>;
    pub async fn resource_policy(&self, resources: &[String], client_id: &str, scopes: &[String]) -> Result<ResourcePolicy, OAuthFailure>; // CON-32 uses it
}
pub struct StoredCode { /* value of P2, serde */ }
```

## Behaviour

`A`, `R` = oauth-provider 1.7.30 (`authorize-Bke2Pai_.mjs`, `resource-challenge-Dk_QUbbx.mjs`), `G` = same `version-DKH3M3_a.mjs`, `M` = packages/auth/src/mcp-oauth.ts, `K` = apps/api/src/bot-access/api-key-routes.ts. *Page(code, text)* = redirect to `<sign-in origin>/api/auth/error?error=<code>&error_description=<text>`. *Client(code, text)* = redirect to the request's `redirect_uri` with `error`, `error_description`, `state` (if any), `iss` added to its query.

### Form of an answer

| Id | Rule | TS |
|---|---|---|
| Z1 | Every answer is a redirect: 302 with `location`; but 200 `{"redirect":true,"url":…}` if the request has `accept` with `application/json` or is a browser fetch (`sec-fetch-mode: cors`). | A:8527-8535 |
| Z2 | `iss` = the issuer (CON-29 K0). Query texts are written as a browser form does (space → `+`). | A:8486-8495 |
| Z3 | If a check fails **before** the redirect address is known to be good (rows Q1–Q3), it is *Client* only when the client exists, is not disabled and the address matches by N1; else *Page*. With `response_mode=fragment` the values go after `#`. | A:8655-8712, 8505-8512 |

### Checks of `authorize`, in this order

| Id | Rule | TS |
|---|---|---|
| Q1 | POST reads a form, GET the query. `request` and `request_uri` together → `invalid_request` `request and request_uri cannot be used together`; `request` → `request_not_supported` `request object not supported`; `request_uri` without `client_id` → `invalid_request` `client_id is required`, with it → `request_uri_not_supported` `request_uri not supported`. | A:8713-8757 |
| Q2 | Types. A name given twice, except `resource`, → `invalid_request` `<name> must not appear more than once`. `response_type` not `code` → `unsupported_response_type`; `redirect_uri` syntax as CON-29 R9; `client_id` needed; `prompt`: words of `none login consent create select_account`, not empty (`prompt must include at least one value`), `none` alone (`prompt=none cannot be combined with other prompt values`); `max_age` whole and ≥ 0 (`max_age must be a non-negative integer`); `code_challenge_method` only `S256`; `dpop_jkt` 43 base64url characters (`dpop_jkt must be a base64url-encoded SHA-256 JWK thumbprint`); `resource` absolute (`resource must be an absolute URI`) without fragment (`resource must not contain a fragment`). Code `invalid_request`, for a bad `resource` word list `invalid_target`; text form as CON-29 R4. Unknown names are kept. | A:452-545, 8513-8516, 3617-3664 |
| Q3 | No `response_type` → `invalid_request` `response_type is required`. | A:8768-8772 |
| Q4 | `prompt` with `select_account` → *Page* `unsupported_prompt_select_account` `unsupported prompt type`. | A:8775 |
| Q5 | *Page* for: client missing `invalid_client` `client not found`; disabled `client_disabled` `client is disabled`; no code grant `unauthorized_client` `client is not authorized to use the authorization_code grant`. An error of CON-31 is answered with its own status and JSON. | A:8777-8780 |
| Q6 | *Page*: http on a non-loopback host, or http at all for a `web` client → `invalid_request` `Redirect URI must use HTTPS (HTTP allowed only for loopback hosts)`; no address or no match by N1 → `invalid_redirect` `invalid redirect uri`. | A:8781-8797; R:1053-1063 |
| Q7 | From here *Client*. Scopes outside the client's stored list → `invalid_scope` `The following scopes are invalid: a, b`. No `scope` → all stored ones, written into the query. | A:8798-8812 |
| Q8 | `claims` present → `invalid_request` `openid scope must be requested when using the claims parameter`. (`openid` is never a stored scope.) | A:8814 |
| Q9 | `resource` given → O-rules; their code and text. | A:8818-8832 |
| Q10 | PKCE is always needed. Missing `code_challenge` or method: text for a client without secret `pkce is required for public clients`; else with `offline_access` `pkce or OIDC nonce is required when requesting offline_access scope`; else `pkce is required for this client` (`invalid_request`). | A:8833-8843; R:1030-1048 |
| Q11 | No session; or `max_age` given and the session older than that (0 is never satisfied); or `prompt` has `login` or `create` → with `none`: *Client* `login_required` `authentication required`; else the consent page with a signed query (S1). | A:8844-8851, 8473-8476 |
| Q12 | `max_age` satisfied → taken out of the query. `prompt` has `consent` → consent page. | A:8852-8856, 8888 |
| Q13 | The client's `skipConsent` is true → code. Else the person's consent row for the client (`referenceId` null) must contain every scope, and then every requested resource; if not, with `none` *Client* `consent_required` `End-User consent is required`, else consent page. | A:8889-8913 |
| Q14 | Else: code (P-rules). | A:8914-8923 |

### Redirect match

| Id | Rule | TS |
|---|---|---|
| N1 | No `#`, user or password. Equal text to a registered address → match. For clients that are not `web`: an http address on `localhost`, `127.*` or `[::1]` matches a registered one if both are equal **after taking out the port** (as text, nothing else changed). | A:8592-8654 |

### Resource

| Id | Rule | TS |
|---|---|---|
| O1 | Each different one: no row → 400 `invalid_target` `requested resource <r> is not configured`; disabled → `requested resource <r> is disabled`; client not linked → `client <id> is not linked to resource(s) <r>`. | A:792-835, 874-898 |
| O2 | Scopes are cut to the row's `allowedScopes`; none left → `invalid_scope` `none of the requested scopes are allowed for resource <r>`. | A:836-846 |
| O3 | The row may set shorter lives (`accessTokenTtl`, `refreshTokenTtl`, seconds) and `dpopBoundAccessTokensRequired`; hand them on. | A:847-872 |

### Signed query

| Id | Rule | TS |
|---|---|---|
| S1 | Page address `<consent page>?<query>`: all values of the request (without `sig`, `ba_pl`), `exp` = now + 600 (seconds), `ba_iat` = now (ms), then `ba_param` once per different name in the query, `ba_param` included, sorted. `sig` = base64 HMAC-SHA-256, key = the sign-in secret, over the pairs sorted by name, then value, written as a form. | A:8963-8987; G:1-53 |
| S2 | Check: exactly one `sig` (a space counts as `+`), equal in constant time with base64 and base64url taken as the same and padding ignored, `exp` not past. Sorting compares UTF-16 units, as JavaScript does. | R:493-503 |

### Consent

| Id | Rule | TS |
|---|---|---|
| Y1 | `mcpConsent` needs a browser session by cookie: a bearer token or API key → UNAUTHORIZED `MCP consent requires a browser sign-in`. Feature off → NOT_FOUND `MCP sign-in is unavailable`. | K:37-41 |
| Y2 | S2 fails, no `client_id`, or any other refusal with a status 400–499 → BAD_REQUEST `Could not continue MCP authorization`. | M:244-261; A:7625-7648 |
| Y3 | `accept` false → no row is written; `url` = *Client* `access_denied` `User denied access` if the address is good (Z3), else *Page* with the same. | A:228-236 |
| Y4 | `prompt` has `login`: the session must be created at or after `ba_iat`; if not, nothing is saved and the answer is again the consent page (new signature). | A:237-243; R:1002-1007 |
| Y5 | Save: row by client, person, `referenceId` null. New or changed: `scopes` = the query's scopes, `resources` = the query's (list), `updatedAt` = now in whole seconds, `requestedUserInfoClaims` empty. An existing row is **replaced** in these fields, not added to. | A:244-284 |
| Y6 | Then `consent` (and for Y4 `login` and `max_age`) is taken out of the query and `authorize` runs again with all its checks; its address is the answer `{"redirect":true,"url"}`. | A:285-299 |
| Y7 | After an accepted answer: signal "account preferences changed". | K:44 |

### Code

| Id | Rule | TS |
|---|---|---|
| P1 | 32 random characters a–z A–Z 0–9. Saved in `verification`: `identifier` = base64url (no padding) SHA-256 of the code, **stored as it is**, `expiresAt` = now + 600 s, times in whole seconds. | A:8935-8952 |
| P2 | `value` = JSON `{"type":"authorization_code","query":{…all values of Q12…},"userId","sessionId","authTime":<session created, ms>,"resource":[…]}`; `referenceId` is left out. TS can redeem it and the reverse. | A:8940-8951, 551-560 |
| P3 | Redirect to the address with `code`, `state` (if any), `iss` set in its query. | A:8956-8961 |
| L1 | `/oauth2/authorize` 30 in 60 s per caller address. | A:8433-8438 |

## Access

`authorize` is public. A code belongs to the signed-in person of the cookie session; a bearer session does not count here. The client never sees the session.

## Transactions and order

`answer_consent`: signature → session → Y3 → Y4 → upsert of the consent in one transaction under the person's row lock (`SELECT … FROM "user" … FOR UPDATE`), so two answers make one row → commit → `authorize`.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `oauthConsent` has **no** unique key for person and client: the row lock on `user` stays necessary. Both `createdAt` and `updatedAt` have no default.
- `ba_iat` and `exp` come from the database clock, the clock of `session."createdAt"`; Y4 compares the two in milliseconds.

## Build steps

1. `signed_query.rs` with a vector from TS. 2. `authorize_query.rs` (pure). 3. N1. 4. O-rules. 5. `authorize`. 6. Code row. 7. Consent and the procedure. 8. Tests.

## Acceptance tests

**Must exist before the run:** 1, 3, 4, 6 and 7. For 1 the coordinator records one signed page address from TS with a test secret.

1. S1, S2: Rust accepts the TS address; one changed value, a second `sig`, a past `exp`, a missing `sig` → refused.
2. Q1–Q8, Q10: one request per text; check *Page* or *Client* and the whole address.
3. N1: table of at least 15 pairs: other port, other path, `localhost` against `127.0.0.1`, `web` client with another port, `#` at the end, user in the address.
4. Z3: a bad request with a foreign redirect address never leads to that address.
5. Q11–Q13: no session; `max_age=0`; `prompt=none` with and without consent; consent with fewer scopes; consent without the resource.
6. Y3–Y6: deny writes nothing; accept writes one row and the address has a code; twice at once → one row, two codes.
7. P1, P2: the table holds the hash, not the code; TS redeems a Rust code (recorded fixture: the JSON shape).
8. Y1: bearer session refused.
9. O1–O3: each text.
10. Y5: a second consent with fewer scopes replaces the list.
11. Z1: `accept: application/json` → 200 with `url`.

## Traps

- The page sends the query text back as the browser shows it: parse, then compare pairs, never the raw text.
- A disabled client is refused also when a consent exists.
- The stored `query` must keep `code_challenge`, `code_challenge_method`, `redirect_uri`, `scope`, `resource`, `dpop_jkt`; CON-32 reads them.
- `redirect_uri` is stored as sent (with its port), not the registered one.

## Open points

- The path `/api/auth/error` is the library's own plain page. If Rust has none, serve a plain-text page with the two values escaped.
