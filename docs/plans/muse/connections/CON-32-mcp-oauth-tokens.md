# CON-32 · Sign-in server for bots' MCP clients, part 4: tokens

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-29, CON-31, CON-30 (`StoredCode`, `resource_policy`), CON-19 (`dpop.rs`) |
| Grade | C — issues and ends access |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `bins/api/src/mcp_oauth/{client_auth,client_assertion,client_keys,token,code_grant,refresh_grant,issue,introspect,revoke}.rs`, `crates/db/src/mcp_oauth_tokens.rs`, `bins/api/tests/mcp_oauth_tokens.rs` |
| Shared lines | `bins/api/src/mcp_oauth/mod.rs`, `crates/db/src/lib.rs`: modules, three routes · `bins/api/src/auth_rate_limit.rs` `route_rule`: the rows of L1 |

## Scope

`POST /api/auth/oauth2/token`, `/introspect`, `/revoke`.

## Today in Rust

Nothing is connected. `PgAuthStore::find_verification` and `consume_verification` apply a transform to the identifier; a code's identifier is already a hash and is stored as it is, so write own statements here.

## Tables

`verification`, `oauthRefreshToken`, `oauthAccessToken`, `oauthClientAssertion`, `oauthConsent`, `session`, `user`. Token columns hold the base64url (no padding) SHA-256, never the token.

## Contract

```rust
pub enum ClientProof { Secret(String), Assertion, None }
pub struct ClientCredentials { pub client_id: Option<String>, pub method: Option<AuthMethod>, pub proof: ClientProof }
pub async fn client_credentials(&self, req: &TokenRequest, endpoint: &str) -> Result<ClientCredentials, OAuthFailure>;
pub async fn checked_client(&self, c: &ClientCredentials, grant: Option<&str>) -> Result<OAuthClientRow, OAuthFailure>;
pub struct Issue<'a> { client: &'a OAuthClientRow, user_id: &'a str, session_id: Option<&'a str>, scopes: Vec<String>, resources: Vec<String>, authorized_resources: Vec<String>, code_id: Option<&'a str>, previous: Option<&'a RefreshRow>, auth_time: Option<DateTime<Utc>>, jkt: Option<String> }
```

## Behaviour

`A`, `R` = oauth-provider 1.7.30 (`authorize-Bke2Pai_.mjs`, `resource-challenge-Dk_QUbbx.mjs`), `M` = packages/auth/src/mcp-oauth.ts. Unless stated a refusal is 400 with the code in brackets: `ig` = `invalid_grant`, `ir` = `invalid_request`, `ic` = `invalid_client`, `is` = `invalid_scope`, `it` = `invalid_target`. All answers have `cache-control: no-store`, `pragma: no-cache`.

### Request

| Id | Rule | TS |
|---|---|---|
| T1 | Only `application/x-www-form-urlencoded`; else 415. A name given twice (except `resource`) → `<name> must not appear more than once` (ir). `grant_type` missing → `grant_type is required` (ir); not one of the two → `unsupported grant_type <g>` (`unsupported_grant_type`). `resource` may come several times; each as CON-30 Q2 (it). | A:719-730, 1512-1536, 7774-7800 |
| L1 | Per caller address in 60 s: token 20, introspect 100, revoke 30. | A:8428-8450 |

### Who is the client

| Id | Rule | TS |
|---|---|---|
| I1 | `client_assertion` or `client_assertion_type`: both needed (`client_assertion and client_assertion_type must both be provided`, ic) → K-rules. | R:848-880 |
| I2 | `authorization` that is not Basic: unreadable → `Invalid authorization header format` (ir); else 401 `unsupported authorization scheme` (ic) with `WWW-Authenticate: <scheme>`. Basic → id and secret, both percent-decoded. | R:742-766, 881-897 |
| I3 | Else `client_id` + `client_secret` in the body → method `client_secret_post`; only `client_id` → `none`. | R:898-911 |
| I4 | `checked_client`, all ic: `client not found`; `client is disabled`; registered method (null = `client_secret_basic`) differs → `client registered for <a> cannot use <b>`; `private_key_jwt` without assertion → `client registered for private_key_jwt must use client_assertion`; secret needed → `client secret must be provided`; secret sent but none stored → `public client, client secret should not be received`; hash differs (constant time) → `invalid client_secret`. If the method was Basic: 401 with `WWW-Authenticate: Basic realm="oauth"`, else 400. | R:729, 785-820 |
| I5 | Grant not allowed → `client is not authorized to use grant type <g>` (`unauthorized_client`). `refresh_token` is allowed for every client with `authorization_code`. Empty list = `authorization_code`. | R:767-776, 821-825 |

### Key sign-in (`private_key_jwt`)

| Id | Rule | TS |
|---|---|---|
| K1 | Texts, all ic: type not `urn:ietf:params:oauth:client-assertion-type:jwt-bearer` → `unsupported client_assertion_type`; `malformed client assertion: invalid JWT header`; `unsupported assertion signing algorithm: <a>` (list of CON-29 P1); `malformed client assertion: invalid JWT payload`; `client assertion must contain sub or iss claim identifying the client`; `client_id in body does not match assertion sub/iss`; `client not found`; `client is disabled`; `client is not registered for private_key_jwt authentication`. | A:5036-5085 |
| K2 | Keys: the stored `jwks`, else from `jwksUri`. The address must be https, without credentials and fragment, public, and of the client id's origin or a trusted origin (`client jwks_uri is not trusted`). Fetch with the fetcher of CON-31: 5 s, 64 KiB, JSON media type, status 200, no redirect, keys valid by CON-29 S7; any failure → `failed to fetch client JWKS`. | A:4735-4781, 4792-4862 |
| K3 | Cache per address 5 minutes, 500 entries. A failed refresh may use the old set until it is 10 minutes old. A `kid` without a key in the cached set → one new fetch, then the check again. | A:4570-4710, 4869-4955, 5096-5112 |
| K4 | Signature, `iss` = `sub` = client, `aud` contains the address of this endpoint or the issuer; failure → **401** `client assertion signature verification failed` with the Basic header of I4. | A:5086-5122 |
| K5 | `client assertion must include exp claim`; `client assertion has expired`; `client assertion exp is too far in the future (max 300s)`; `client assertion iat is too far in the past (max 300s)`; `client assertion must include jti claim`. | A:4960-4987 |
| K6 | Single use: insert `oauthClientAssertion` with id = base64url of the first 24 bytes of SHA-256(`private_key_jwt:<client id>:<jti>`) and `expiresAt` = `exp`. Conflict → `client assertion jti has already been used`. | A:4988-5025 |

### Code → tokens, in this order

| Id | Rule | TS |
|---|---|---|
| C1 | `client_id is required`, `code is required`, `Either code_verifier or client_secret is required` (all ir; an assertion counts as a secret). Then I4, I5. | A:2308-2329 |
| C2 | Row by hash of the code. Missing or past → X1. Value not readable → `malformed verification value` (ig). | A:2250-2266 |
| C3 | Other client → `invalid client_id` (ig). `redirect_uri` missing → `redirect_uri is required` (ir); different text → `redirect_uri mismatch` (ig). | A:2271-2292 |
| C4 | `resource` in the request must be part of the authorized ones → `requested resource not authorized` (it). None in the request → the authorized ones. | A:2293-2302 |
| C5 | Scopes of the code against the client's list now: `client does not allow scope <s>` (is). | A:2332-2338; R:777-784 |
| C6 | Verifier missing → `PKCE is required for this client` (ir). base64url SHA-256 of it ≠ stored challenge → `code verification failed` (ig). | A:2339-2367 |
| C7 | Person gone → `missing user, user may have been deleted` (`invalid_user`). Session gone or past → `session no longer exists` (ir). | A:2368-2386 |
| C8 | DPoP (D-rules), checked but not yet reserved. **So far nothing is changed**: every refusal above leaves the code usable. | A:2387-2395, 1969-1994 |
| C9 | Delete the code row (by its id, `RETURNING`). No row → X1. Then reserve the proof; taken → `DPoP proof jti has already been used` (`invalid_dpop_proof`), the code is spent. Then G-rules. | A:2396-2417 |
| X1 | Delete all `oauthAccessToken` and `oauthRefreshToken` rows with `authorizationCodeId` = hash of the code, then `invalid code` (ig). | A:1827-1844, 2236-2249 |

### Refresh → tokens, in this order

| Id | Rule | TS |
|---|---|---|
| F1 | `Missing required client_id`, `Missing a required refresh_token for refresh_token grant` (ir). I4, I5. | A:2468-2486 |
| F2 | Row by hash: none → `session not found` (ig). Other client, or past → `invalid refresh token` (ig). | A:2487-2505 |
| F3 | `resource` not among the row's → `requested resource invalid` (it). A scope not in the row → `unable to issue scope <s>` (is). Then C5's check. | A:2506-2520 |
| F4 | The row has no `offline_access` and its session is gone → `invalid refresh token`. | A:2521-2525; R:447-467 |
| F5 | Row already `revoked`: first the proof if the row is bound to a key; then delete **all** refresh tokens of this person with this client, and all their access tokens that came from a refresh token; `invalid refresh token`. There is no grace time. | A:2526-2551, 1795-1826 |
| F6 | Person gone → `user not found` (ir). Else G-rules; scopes = asked or the row's. | A:2552-2568 |

### Issue

| Id | Rule | TS |
|---|---|---|
| G1 | CON-30 O-rules again with client, scopes, resources. Access token life = the smaller of 300 s and the row's value; refresh token = the smaller of 30 days and the row's value. | A:1905-1932, 2115-2135 |
| G2 | With a resource the access token is a JWT (CON-29 `sign_access_token`): `rakazo_mcp_consent`, `sub`, `aud` (text if one), `client_id`, `azp`, `scope`, `sid` (left out if none), `iss`, `iat`, `exp`, `jti` (32 random), `cnf: {"jkt"}` if bound. It is not stored. | A:1588-1613 |
| G3 | `rakazo_mcp_consent` = id of the newest consent of this person and client that has the resource and `mcp:use`; none → `invalid_grant` without a text. | M:74-88 |
| G4 | Without a resource: 32 random letters, stored as a row in `oauthAccessToken` (client, session, person, code id, scopes, resources empty, refresh id, `confirmation`, times). `/api/mcp` does not accept it. If its refresh row is gone meanwhile, delete it again and answer `invalid_grant`. | A:1719-1760 |
| G5 | Refresh token only if the client may refresh and `offline_access` is in the old row or in the scopes: 32 random letters, row with the **cut** scopes of G1, resources = the old row's or all authorized ones, `authTime`, `authorizationCodeId`, `confirmation`, `sessionId` = the old row's. | A:1845-1902, 2136-2145 |
| G6 | With an old row: `UPDATE … SET revoked = now, "rotatedAt" = now WHERE id = … AND revoked IS NULL`; 0 rows → `invalid refresh token` (ig), nothing new is stored. | A:1845-1902 |
| G7 | Answer: `access_token`, `expires_in`, `expires_at` (seconds), `token_type` `Bearer` or `DPoP`, `refresh_token` (if any), `scope`. | A:2192-2201 |

### DPoP at the token address

| Id | Rule | TS |
|---|---|---|
| D1 | Needed if: the client has `dpopBoundAccessTokens`, the resource row demands it, the code has `dpop_jkt`, or the refresh row has `confirmation.jkt`. Missing → `DPoP proof header is required` (`invalid_dpop_proof`, 400). | A:1934-1944 |
| D2 | Present (needed or not) → CON-19 D-rules without a token, method POST, address of `/oauth2/token`, expected key from the refresh row, else the code. The new tokens are bound to it. | A:1945-1957 |

### Introspect and revoke

| Id | Rule | TS |
|---|---|---|
| S1 | Introspect needs a secret or an assertion: else 401 `missing required credentials` (ic) with the Basic header. Token missing → `missing a required token for introspection` (ir). A leading `Bearer `/`DPoP ` is dropped. | A:2852-2872 |
| S2 | Order: JWT, stored access token, refresh token; `token_type_hint` limits it to one kind, another hint is ignored. | A:2873-2900 |
| S3 | `{"active":false}` for: unknown, past, revoked, client missing or disabled, session gone, and for a caller that neither issued the token nor is linked to one of its resources. A refresh token only for its own client. | A:2605-2772 |
| S4 | Active: the JWT's claims, or `iss aud client_id azp sub sid exp iat scope`, with `active` true, `client_id`, `token_type`, `cnf` if bound. | A:2640-2650, 2690-2755 |
| V1 | Revoke: no client id → 401 as S1; a client without a secret may revoke by its id. | A:7263-7279 |
| V2 | A valid JWT of this server → `unsupported_token_type` `JWT access tokens are self-contained and cannot be revoked server-side`. | A:7125-7158 |
| V3 | Stored access token of this client → deleted. Refresh token of this client → `revoked` = now on the condition `IS NULL`, its access tokens deleted; already revoked → F5's deletion. Everything else (unknown, of another client) → 200 with an empty answer (`null`). | A:7159-7262, 7280-7312 |

## Access

Public routes; a client proves itself by I/K. No answer says whether a token of another client exists.

## Transactions and order

- C9 and G: one transaction: delete code, reserve proof, insert the refresh row (and G4). The signature is made before COMMIT, the answer after it. If the proof is taken, commit the deletion of the code and refuse.
- X1 and F5 commit **although** the answer is a refusal.
- F: G6 and the new row in one transaction.
- Key fetch (K2) before any transaction.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- No row security. Insert the refresh row first, then the access row whose `refreshId` points at it (`CASCADE`).
- Sessions: a deleted session leaves `sessionId` null (`SET NULL`), so "the session is gone" in F4 and S3 means: no `offline_access`, the row came from a sign-in (code id present), and `sessionId` is null or the session is past its end.
- All times are compared in SQL with `clock_timestamp()`. `token` is unique in both token tables.

## Build steps

1. `client_auth.rs`. 2. `client_keys.rs`, `client_assertion.rs`. 3. `issue.rs`. 4. Code grant. 5. Refresh grant. 6. Introspect, revoke. 7. Tests.

## Acceptance tests

**Must exist before the run:** 1–6, 8 and 10.

1. Whole path: register → authorize → consent → code → token → `/api/mcp` lists bots → refresh → again.
2. C-rules: one request per text; after each refusal before C9 the same code still works.
3. Code used twice → second refused and the first tokens are gone.
4. The same code twice at the same moment → exactly one answer with tokens; afterwards no token of it works (X1).
5. F5: an old refresh token used again → the new one is dead too; another client's tokens of the same person stay.
6. The same refresh token twice at the same moment → one success; the loser gets `invalid refresh token`.
7. I4: each text and status, Basic and post.
8. K-rules: each text; the same assertion twice; key on the address changed → one new fetch; redirect not followed.
9. D1, D2: bound code, bound refresh token, wrong key, missing proof.
10. G3: consent removed between code and token → `invalid_grant`, no row is stored.
11. F4: session ended: a row with `offline_access` still works and its new access token has no `sid`; one without does not.
12. G1, G5: resource row with shorter lives.
13. S, V: each rule; a foreign client learns nothing.
14. A refresh token stored by TS works in Rust, and the reverse (recorded rows).

## Traps

- F5 and X1 delete before they refuse: do not let the error roll the deletion back.
- An access token from F4 without `sid` cannot be used at `/api/mcp` (CON-19 needs `sid`). That is as in TS: the person signs in again.
- `expires_at` is in the answer, clients read it.
- Times are whole seconds in these tables.

## Open points

- A sign-out (other area) deletes the session; TS also ends the tokens of that session without `offline_access`. Here F4, S3 and CON-19 G2 look at the session on each use, so leftover rows have no effect. They are never swept, as in TS.
- `rotationReplay…` columns stay null: no grace time is configured.
