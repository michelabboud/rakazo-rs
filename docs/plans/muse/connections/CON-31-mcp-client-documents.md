# CON-31 · Sign-in server for bots' MCP clients, part 2: clients named by a web address

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-29 |
| Grade | C — fetches an address the caller names and stores a sign-in client from it |
| Size | about 800 new lines without tests |
| Files you may create or edit | `bins/api/src/mcp_oauth/{client_document,client_document_cache,client_lookup}.rs`, `crates/db/src/mcp_oauth_clients.rs`, `bins/api/tests/mcp_oauth_client_documents.rs` |
| Shared lines | `bins/api/src/mcp_oauth/mod.rs`: three modules and the cache field |

## Scope

`McpOAuth::client(client_id)`, the one lookup every later package uses, including ids that are https addresses: fetch, check, cache and store their document.

## Today in Rust

Nothing. `crates/adapters/src/safe_http.rs` `fetch_safe_http_request` checks every DNS answer, pins the address and does not follow redirects: use it, with https only.

## Tables

`oauthClient`, `oauthClientResource`. Rows from a document have `clientDiscoveryId` `cimd` and `clientId` = the address exactly as sent.

## Contract

```rust
pub enum ClientLookup { Found(OAuthClientRow), Missing }
impl McpOAuth { pub async fn client(&self, client_id: &str) -> Result<ClientLookup, OAuthFailure>; }
pub trait DocumentFetcher: Send + Sync {      // real one uses safe_http; tests give their own
    fn get(&self, url: &str, headers: &[(String, String)]) -> BoxFuture<'_, Result<DocumentResponse, FetchProblem>>;
}
pub enum FetchProblem { TimedOut, Busy, Failed }
```

`DocumentFetcher` is reused by CON-32 for a client's key list; it takes the size limit as a parameter.

## Behaviour

`C` = `@better-auth/cimd` 1.7.30 `dist/index.mjs`, `N` = its `dist/node.mjs`, `A`, `R` = oauth-provider 1.7.30 (`authorize-Bke2Pai_.mjs`, `resource-challenge-Dk_QUbbx.mjs`). Every refusal is 400 `invalid_client` with the text given, unless stated.

### Lookup

| Id | Rule | TS |
|---|---|---|
| U1 | An id that is empty or has a character outside space to `~` → `Missing`. | R:517-523 |
| U2 | Row found, `clientDiscoveryId` null → the row. | R:540-543 |
| U3 | Row found with `cimd` → U5 with the row. Row with any other discovery id, or an id that is no https address → `Missing`. | R:533-539 |
| U4 | No row and the id parses as an https address → U5. Else `Missing`. | R:543-552; C:23-31 |
| U5 | Cache entry still fresh: entry already saved and a row exists → the row; else save it (D-rules) and return the row. No fresh entry → fetch, then save. A failed fetch is an error, **also when a row exists**: old data is never used instead. | C:924-996 |

### The address

| Id | Rule | TS |
|---|---|---|
| V1 | In this order on the text as sent: a path part `.` or `..`, also as `%2e` (any case) → `client_id URL MUST NOT contain dot segments`; `#` → `client_id URL MUST NOT contain a fragment`; not readable → `client_id is not a valid URL`; not https → `client_id URL must use HTTPS`; not starting with `https://`, or with `\`, or no authority → `client_id URL MUST use an explicit HTTPS authority form`; the first of `/ ? #` after the authority is not `/` → `client_id URL MUST contain an explicit path component`; user or password → `client_id URL MUST NOT contain credentials`; host not public → `client_id URL must not target a private or reserved address`. | C:39-58 |
| V2 | Path `/` or a query is accepted and logged as a warning. | C:59-67 |

### Fetch

| Id | Rule | TS |
|---|---|---|
| F1 | GET, `accept: application/json`, with an older entry its `if-none-match` and `if-modified-since`. 5 s for everything, no redirect, body at most 5,120 bytes (checked by `content-length` and while reading). | C:363-445 |
| F2 | Texts: time over `Metadata document fetch timed out after 5000ms`; connection, refused address or redirect `Failed to fetch metadata document (network error or redirect blocked)`; 304 without a validator sent `Metadata document returned 304 without a conditional validator`; other status `Metadata document fetch returned HTTP <n>`; content type not `application/json` or `application/…+json` → `Metadata document must be JSON (got Content-Type "<t or (none)>")`; too large `Metadata document exceeds 5KB size limit`; no JSON `Metadata document is not valid JSON`. | C:363-445 |
| F3 | At most 16 name lookups wait at once; one more → 429 `temporarily_unavailable` `metadata DNS lookup capacity exceeded`. | N:83-163; C:281-290 |
| F4 | Before a fetch, in this order, each refusal 429 `temporarily_unavailable`: the last fetch of this id started less than 1 s ago `metadata document fetch is within the per-client minimum interval`; 16 running `global metadata fetch concurrency limit exceeded`; 4 running for the origin `metadata fetch concurrency limit exceeded for client origin`; 120 starts in the last 60 s `global metadata fetch rate limit exceeded`; 30 for the origin `metadata fetch rate limit exceeded for client origin`. | C:486-492, 798-823 |
| F5 | F4's 1 s counts after a **failed** fetch; after a success the mark is removed. | C: startFetch |
| F6 | Several requests for one id share one running fetch; a waiting request waits at most 10 s, then it fetches itself under F4. | C: joinFetch |
| F7 | All of this is memory of the process: at most 1,000 entries, the one unused longest goes first. The tables for ids and origins have the same size; an entry with a running fetch, or with starts in the last 60 s (origins) or 1 s (ids), is not removed; if none can go → 429 `metadata fetch client state is at capacity` / `metadata fetch origin state is at capacity`. | C: createCimdResolver |

### Freshness

| Id | Rule | TS |
|---|---|---|
| H1 | Base lifetime 60 minutes. `no-store`, `private` or `vary: *` → not cached. `no-cache` → cached, but at once old (so only its validators are used). | C:593-605 |
| H2 | Lifetime from `s-maxage`, else `max-age`, less the age; else `expires` − `date` less the age. Age = the larger of header `age` and now − `date`. A value that is no whole number, or given twice → 0. The result is at most 60 minutes. | C:606-628 |
| H3 | After a 304 the new headers replace the old ones one by one; a missing one keeps the old. | C:629-640 |

### The document

| Id | Rule | TS |
|---|---|---|
| O1 | Not an object → `metadata document is not a JSON object`. A key of this list → `metadata document MUST NOT contain "<key>"`: `disabled client_secret client_secret_expires_at client_id_issued_at skip_consent enable_end_session require_pkce reference_id user_id resources clientSecret clientDiscoveryId skipConsent enableEndSession requirePKCE referenceId userId clientId applicationType tokenEndpointAuthMethod redirectUris postLogoutRedirectUris grantTypes responseTypes scopes expiresAt createdAt updatedAt softwareId softwareVersion softwareStatement backchannelLogoutUri backchannelLogoutSessionRequired jwksUri dpopBoundAccessTokens subjectType`. | C:91-101; A:3857-3896 |
| O2 | Types as CON-29 R3 (without `skip_consent`), plus `client_id` not blank. First problem → `<path or "metadata document">: <text>`. | C:102-109; A:608-613 |
| O3 | Then in order: `client_id "<v>" does not match the metadata document URL` (compared as text); `client_name must be a non-empty string`; `backchannel_logout_uri` / `backchannel_logout_session_required` as O1; auth method `client_secret_post`, `_basic`, `_jwt` → `symmetric auth method "<m>" is prohibited for Client ID Metadata Document clients`; others than none/private_key_jwt → `token_endpoint_auth_method must be "none" or "private_key_jwt" for Client ID Metadata Document clients`; `private_key_jwt requires either jwks or jwks_uri in the metadata document`; `jwks must contain only structurally valid public keys` (CON-29 S7); `jwks_uri must not contain credentials` / `… a fragment` / `jwks_uri must be a valid URL`. | C:110-157 |
| O4 | `redirect_uris` missing, or one is neither http(s) nor a private scheme of CON-29 R9 → `redirect_uris must be a non-empty array of absolute HTTP(S) or private-use URIs`. | C:158-165 |
| O5 | `client_uri`, `logo_uri`, `tos_uri`, `policy_uri`: `<f> is not a valid URL`, `<f> must use HTTP(S)`, `<f> must not contain credentials`, `<f> must not point to a private or reserved address`. | C:166-196 |
| O6 | `post_logout_redirect_uris`: same origin as the id, or http(s) on a loopback host, or a reverse-domain private scheme; else `post_logout_redirect_uris value "<v>" must have the same origin as client_id (<origin>)`; other schemes `all values for post_logout_redirect_uris must use HTTP(S) or a private-use scheme`. | C:197-240 |
| O7 | No auth method → `none`. | C:241-247 |

### Saving

| Id | Rule | TS |
|---|---|---|
| D1 | The checks CON-29 R5–R8 run again with these differences: `application_type` stays empty if not given and then the **native** rules of R8 apply; the grants are only checked to share one with the server and are stored **as sent**; `jwks` and `jwks_uri` together → `jwks and jwks_uri are mutually exclusive`; `jwks_uri` must be https (`jwks_uri must use HTTPS`), public (`jwks_uri must not point to a private or reserved address`) and of the id's origin or a trusted origin of the deployment, else `jwks_uri must belong to a trusted origin or the Client ID Metadata Document origin`. Code `invalid_client_metadata`. | A:5399-5530 |
| D2 | New row: as R11, without secret, `clientDiscoveryId` `cimd`, `userId` null, `applicationType` null if not given, with the link to the resource. | A:5575-5716, 5757-5790 |
| D3 | Existing row: UPDATE on `clientId` **and** `clientDiscoveryId`. `createdAt`, `disabled`, `skipConsent`, `enableEndSession`, `clientCredentialsScopes` stay. These are cleared when the document leaves them out (lists to empty, others null): name, uri, icon, tos, policy, contacts, jwks, jwksUri, softwareId, softwareVersion, softwareStatement, postLogoutRedirectUris, responseTypes, dpopBoundAccessTokens. `subjectType` keeps its value. `updatedAt` = now. No row changed → `client no longer exists`. The link is added if missing. | A:5234-5264, 5640-5665 |
| D4 | Two servers insert at once: on a conflict read the row again, and if it is a `cimd` row do D3 once. A row of another kind → `client_id is already owned by a different registration source`. | A:5735-5813 |
| D5 | If saving fails, the cache entry is removed and F5 counts as a failed fetch. | C: persistFetchedMetadata |

## Access

The lookup is public (anyone may name a client). `disabled` is **not** judged here; CON-30 and CON-32 refuse a disabled client with their own text.

## Transactions and order

Address checks → permits → fetch (no transaction open) → document checks → transaction (row, link) → commit → mark the cache entry as saved.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- No row security. Insert with `ON CONFLICT ("clientId")` and D3's condition on `clientDiscoveryId`; the resource row exists before the link.

## Build steps

1. V1 and O-rules as pure functions. 2. H-rules with the clock as a parameter. 3. Cache and permits. 4. Save functions. 5. `client()`. 6. Tests with a fetcher of your own.

## Acceptance tests

**Must exist before the run:** 1, 3, 5 and 7.

1. V1: each text, with `%2E%2e`, `https:/x`, `https:\\x`, `https://h?x`, `https://127.0.0.1/a`, `https://[::1]/a`.
2. F1, F2: each text; a redirect is not followed; 5,120 bytes pass, 5,121 do not, also without `content-length`.
3. O1–O6: each text; a document whose `client_id` differs only in a trailing slash is refused.
4. H1–H3: a table with at least 12 header sets and the expected lifetime.
5. U5: fresh entry → no fetch; old entry and failing server → error although a row exists; 304 → row stays, entry is fresh again.
6. F4–F6: ten requests at once → one fetch; a failure, then at once a second request → the 1 s text; the 5th running fetch of one origin.
7. D3: an operator disabled the client; a refresh keeps it disabled; a removed `logo_uri` becomes null.
8. D4: two servers insert at once → one row, both get it.
9. D1: no `application_type`, `http://localhost:1/cb` is accepted; `jwks_uri` on another origin is refused.
10. F7: 1,001st entry.

## Traps

- The id is compared and stored as text. Never store the parsed form (`https://h/A%41` stays so).
- A refusal by F4 is 429, not 400; CON-30 shows it as an error page, CON-32 as JSON.
- `grant_types` of a document may contain grants this server does not have; keep them, do not refuse.

## Open points

- The document ranges Rust treats as not public are a little wider than in the library; a document on such an address fails in Rust only.
