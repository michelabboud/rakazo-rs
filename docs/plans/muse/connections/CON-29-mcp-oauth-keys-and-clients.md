# CON-29 · Sign-in server for bots' MCP clients, part 1: keys, descriptions, registration

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing |
| Grade | C — signing keys, registration of sign-in clients |
| Size | about 1,150 new lines without tests |
| Files you may create or edit | `bins/api/src/mcp_oauth/{mod,config,jws,keys,error,metadata,redirect_uri,register}.rs`, `crates/db/src/mcp_oauth_clients.rs`, `bins/api/tests/mcp_oauth_clients.rs` |
| Shared lines | `crates/db/src/lib.rs`: one module · `bins/api/src/lib.rs`: one module · `bins/api/src/app.rs`: merge `mcp_oauth::metadata_router` at the root and `mcp_oauth::auth_router` under `/api/auth` · `bins/api/src/auth_rate_limit.rs` `route_rule`: the row of L1 |

## Scope

`GET /api/auth/jwks`, `POST /api/auth/oauth2/register`, the three description documents (P1–P3), the list of allowed `/oauth2/*` paths, the resource row, pruning of unused clients.

Not here: client ids that are web addresses (CON-31), authorize and consent (CON-30), token, revoke and introspect (CON-32), the `/api/mcp` endpoint (CON-19).

## Today in Rust

- `crates/auth/src/mcp_oauth.rs` has the constants, `mcp_oauth_config`, `is_mcp_oauth_endpoint` and `registration_metadata_forbidden`. Use them. Nothing calls them today. **Do not use** its `DpopReplayCache`: it is memory of one process.
- `crates/auth/src/oauth_tokens.rs` 140–199: `seal_ts_oauth_token`, `open_ts_oauth_token`, `ts_oauth_secret_from_env` read and write the sealed form of the library.
- `ring` 0.17 is a direct dependency of `bins/api` only. All signature code of this area stays in `bins/api`.

## Tables

`jwks` (id, publicKey, privateKey, createdAt, expiresAt, alg, crv) · `oauthResource` · `oauthClient` · `oauthClientResource`. Table and column names are case-sensitive, quote them. The TS server and Rust use the **same rows**, so a token signed by one is accepted by the other.

## Contract

```rust
pub struct McpOAuth { pub config: McpOAuthConfig, pool: PgPool, secret: …, /* caches */ }
impl McpOAuth {
    pub fn from_process(pool: PgPool) -> Option<Arc<Self>>;          // None: K0
    pub async fn sign_access_token(&self, claims: &serde_json::Value) -> Result<String, OAuthFailure>;
    pub async fn own_keys(&self) -> Result<Vec<PublicJwk>, OAuthFailure>;
}
pub enum JwsAlg { EdDsa, Es256, Es384, Rs256, Rs384, Rs512, Ps256, Ps384, Ps512 }
pub fn verify_jws(alg: JwsAlg, jwk: &serde_json::Value, signing_input: &[u8], signature: &[u8]) -> Result<(), JwsError>;
pub fn validate_public_jwks(input: &serde_json::Value) -> Result<Vec<serde_json::Value>, &'static str>;
pub struct OAuthFailure { status: u16, error: &'static str, description: Option<String>, headers: … } // IntoResponse: E1
```

`crates/db`: `OAuthClientRow` (every column), `find_client(client_id)`, `insert_client_with_link(tx, …)`, `ensure_resource(…)`, `prune_unused_clients(…)`.

## Behaviour

`M` = packages/auth/src/mcp-oauth.ts, `F` = packages/auth/src/mcp-oauth-config.ts, `B` = apps/api/src/bot-access/mcp-route.ts. The sign-in library is `@better-auth` 1.7.30: `A` = oauth-provider `dist/authorize-Bke2Pai_.mjs`, `J` = better-auth `dist/plugins/jwt/`, `W` = core `dist/utils/redirect-uri.mjs`, `X` = mcp `dist/index.mjs`. The rules below are complete; you need no library file.

### Configuration

| Id | Rule | TS |
|---|---|---|
| K0 | Resource = `<web origin>/api/mcp`, issuer = origin of the sign-in address, consent page = `<web origin>/mcp/connect`. Both must be https, or http on exactly `localhost`, `127.0.0.1` or `[::1]`. Else the whole feature is off: P1–P3 and every `/oauth2/*` path answer 404. | F:5-21; B:21-35 |
| K1 | Scopes `mcp:use`, `offline_access`. Grants `authorization_code`, `refresh_token`. Access token 300 s, refresh token 30 days, code 600 s. | M:57-99 |
| K2 | Under `/api/auth/oauth2/` only `authorize`, `introspect`, `register`, `revoke`, `token` answer. `consent` answers 404 over HTTP with `{"error":"Not available in version 1"}` (it is the procedure `mcpConsent`). Every other path there and `/admin/oauth2/*` → 404. | M:25-55; apps/api/src/app.ts (auth mount) |

### Keys

| Id | Rule | TS |
|---|---|---|
| S1 | A row holds `publicKey` = JSON of the public JWK (`kty` OKP, `crv` Ed25519, `x`), `privateKey` = JSON **string** whose content is the sealed JSON of the private JWK (with `d`). Sealed as `seal_ts_oauth_token` does, with the deployment's sign-in secret. `alg` `EdDSA`, `crv` `Ed25519`, `expiresAt` null. | J: utils, adapter |
| S2 | To sign, take the newest row that is not expired and has `alg` EdDSA or null. No row → create one. Two servers may create one each at the same moment; both stay valid, the newest signs. | J: sign |
| S3 | Token header `{"typ":"at+jwt","alg":"EdDSA","kid":<row id>}`; compact form, base64url without padding. | A:1588-1613 |
| S4 | A private key that does not open with the current secret → the request fails with 500; log the row id, never the content. Do not create a new key instead. | J: sign |
| S5 | `GET /api/auth/jwks` → `{"keys":[…]}`: the public JWK of every row that is not expired, each with `kid`, `alg`, `crv`. No private member ever. | J: index |
| S6 | Signature checks: exactly the algorithms of `JwsAlg`. The key type must fit the algorithm (RSA for RS/PS, P-256 for ES256, P-384 for ES384, Ed25519 for EdDSA); RSA keys 2048–8192 bits; EC signatures in the fixed form (r‖s). | A:3674-3729 |
| S7 | `validate_public_jwks`: an object with a non-empty `keys` list, else `jwks must be an RFC 7517 JWK Set object with a non-empty keys array`; `kty` oct or any of `k d p q dp dq qi oth priv` → `jwks must contain only public asymmetric keys`; unknown type, curve or a missing member → `jwks keys must be supported public JWKs with required key parameters`; an `alg` that does not fit → `jwks key alg must be supported for private_key_jwt and compatible with its key type and signing curve`. | A:3731-3759 |

### Description documents

| Id | Rule | TS |
|---|---|---|
| P1 | `GET /.well-known/oauth-authorization-server`: `scopes_supported`, `issuer`, `authorization_endpoint`, `token_endpoint`, `jwks_uri` (`<base>/jwks`), `registration_endpoint`, `introspection_endpoint`, `revocation_endpoint` (base = `<sign-in origin>/api/auth`, paths `/oauth2/authorize` …), `response_types_supported` `["code"]`, `response_modes_supported` `["query"]`, `grant_types_supported`, `token_endpoint_auth_methods_supported` `["none","client_secret_basic","client_secret_post","private_key_jwt"]`, `introspection_…` and `revocation_endpoint_auth_methods_supported` the same without `none`, for all three `…_auth_signing_alg_values_supported` `["RS256","RS384","RS512","PS256","PS384","PS512","ES256","ES384","EdDSA"]`, `code_challenge_methods_supported` `["S256"]`, `authorization_response_iss_parameter_supported` true, `dpop_signing_alg_values_supported` `["EdDSA","ES256","PS256","RS256"]`, `backchannel_logout_supported` true, `backchannel_logout_session_supported` true, `client_id_metadata_document_supported` true. | A:3409-3486 |
| P2 | P1 is served with `cache-control: public, max-age=15, stale-while-revalidate=15, stale-if-error=86400`. | A:3518-3527 |
| P3 | `GET /.well-known/oauth-protected-resource` and `GET /.well-known/oauth-protected-resource/api/mcp`: `{"resource","authorization_servers":[issuer],"bearer_methods_supported":["header"],"dpop_signing_alg_values_supported":[as P1],"scopes_supported":["mcp:use"]}`. | X:122-135, 190-216; B:21-35 |

### Resource row

| Id | Rule | TS |
|---|---|---|
| Q1 | `ensure_resource`: insert `oauthResource` with `identifier` = resource, `name` `Rakazo MCP`, `allowedScopes` both scopes, `dpopBoundAccessTokensRequired` false, `disabled` false, `policyVersion` 1, the rest null; on a conflict with `identifier` do nothing. An existing row is **never** changed: an operator may have disabled it. Called once per process before the first use and again when a lookup finds no row. | A:1049-1066, 1178-1230 |

### Registration

| Id | Rule | TS |
|---|---|---|
| R1 | Before anything else: a body with `backchannel_logout_uri` or `jwks_uri` → 400 `{"error":"invalid_client_metadata"}`. | M:45-50 |
| R2 | A valid browser session is not needed. With one, `userId` is that person. Without one, an `Authorization: Bearer …` header → 401 `invalid_token` `Invalid initial access token` with `WWW-Authenticate: Bearer error="invalid_token"`; a Bearer header that cannot be read → 400 `invalid_request` `Malformed initial access token Authorization header`, same header form. | A:5139-5188, 5357-5368 |
| R3 | Body fields and their types: `redirect_uris` (list, at least 1), `scope`, `client_name` (not blank: `client_name cannot be empty`), `client_uri`, `logo_uri`, `contacts` (list of non-empty texts, at least 1), `tos_uri`, `policy_uri`, `software_id`, `software_version`, `software_statement`, `post_logout_redirect_uris` (list, at least 1), `token_endpoint_auth_method`, `jwks`, `grant_types` (list, at least 1), `response_types` (only `code`), `application_type` (`web`/`native`), `subject_type` (`public`/`pairwise`), `dpop_bound_access_tokens` (boolean), `resources` (list of absolute addresses without fragment), `skip_consent` must be absent: `skip_consent cannot be set during dynamic client registration`. Unknown fields are dropped. | A:572-596 |
| R4 | The first problem in that order gives the answer. Error code by field: `redirect_uris` → `invalid_redirect_uri`, `software_statement` → `invalid_software_statement`, `resources` → `invalid_target`, others `invalid_client_metadata`. Text: missing `<field> is required`; wrong type `<field> must be a <type>`; not in the list `<field> must be one of: a, b`; else `<field>: <text>`. | A:3617-3664 |
| R5 | `grant_types`: keep those this server has. None left → 400 `invalid_client_metadata` `no mutually supported grant_type among <as sent, joined by ", ">`. If `authorization_code` was sent and dropped, `response_types` is dropped too. Without a session `client_credentials` never remains (K1). | A:5206-5220, 5370-5386 |
| R6 | Missing fields: auth method `client_secret_basic`, grants `["authorization_code"]`, response types `["code"]` when that grant is there. `application_type` missing → `native` if one redirect address has a scheme other than http(s), or is http on exactly `localhost`, `127.0.0.1` or `[::1]`; else `web`. | A:5194-5232, 5281-5327 |
| R7 | Checks in this order, each 400 with the code in brackets (`icm` = `invalid_client_metadata`): `unsupported token_endpoint_auth_method <m>` (icm); no redirect address with the code grant: `Redirect URIs are required for authorization_code and implicit grant types` (`invalid_redirect_uri`); R8 for each address; post-logout addresses: `post-logout redirect URI must be an absolute URI without credentials: <uri>`, then `Redirect URI must use HTTPS (HTTP allowed only for loopback hosts): <uri>` (`invalid_redirect_uri`); code grant without `code`: `When 'authorization_code' grant type is used, 'code' response type must be included` (icm); the reverse: `When 'code' response type is used, 'authorization_code' grant type must be included` (icm); `pairwise subject_type requires server pairwiseSecret configuration` (icm); a scope outside K1: `cannot request scope <s>` (`invalid_scope`); `jwks` by S7 (icm); `private_key_jwt` without keys: `private_key_jwt requires either jwks or jwks_uri` (icm). | A:5399-5560 |
| R8 | Redirect address, code `invalid_redirect_uri`, the address at the end of each text. Not absolute: `redirect URI must be an absolute URI: `. With `#`, user or password: `redirect URI must not include credentials or a fragment: `. Host `localhost.`: `redirect URI localhost must not include trailing dots: `. **web**: https and not a loopback host, else `web clients require https redirect URIs on non-loopback hosts: `. **native**: https on loopback → `native clients must not use https loopback redirect URIs: `; http only on the three exact hosts as written, else `native clients may use http only on the exact loopback hosts localhost, 127.0.0.1, or [::1]: `; other schemes by R9, else `native private-use redirect URI schemes must not use a reserved scheme; they must be an authority-free reverse-domain URI or a custom-scheme URI with a host and a path: `. | A:5281-5356 |
| R9 | A private scheme is accepted in two forms: (a) reverse-domain scheme with at least one dot (`^[a-z](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+$`, any case), no host, the rest starts with one `/`; (b) host and path present and the scheme is none of `http https ws wss file ftp mailto javascript data vbscript blob about view-source`. Before R7 the schemes `javascript data vbscript` are refused in R3: `URL cannot use javascript:, data:, or vbscript: scheme`; a fragment: `Redirect URI must not contain a fragment component`. | W:5-88 |
| R10 | `resources` may name only the resource of K0, else 400 `invalid_target` `requested resource <r> is not allowed for client registration`. The resource row missing after Q1: `requested resource <r> does not exist`; disabled: `requested resource <r> is disabled`. | A:5309-5329 |
| R11 | Saved row: `id` new, `clientId` 32 random letters a–z A–Z; `clientSecret` for `client_secret_basic`/`_post` the base64url (no padding) SHA-256 of 32 random letters, else null; `clientDiscoveryId` null; `scopes` **always both** scopes, whatever was asked; `clientCredentialsScopes` empty; `requirePKCE` null; `jwks` as JSON text; `createdAt` = `updatedAt` = now in whole seconds; one `oauthClientResource` row to the resource. Client and link in one transaction. | A:5575-5716 |
| R12 | 201, body from the saved row: `client_id`, `client_secret` (clear, only here), `client_secret_expires_at` 0 (only with a secret), `scope` `mcp:use offline_access`, `user_id` if any, `client_id_issued_at`, the sent names, `redirect_uris`, `token_endpoint_auth_method`, `grant_types`, `response_types`, `application_type`, `resources`. Null fields are left out; `disabled` false is sent. Headers `cache-control: no-store`, `pragma: no-cache`, also on errors. | A:5717-5730, 5890-5940 |
| R13 | After a successful registration, best effort: delete at most 100 clients with `createdAt` older than 30 days, `userId` null, `clientDiscoveryId` null and no consent row. A failure is logged and changes nothing in the answer. | M:100-122 |

### Errors and limits

| Id | Rule | TS |
|---|---|---|
| E1 | `{"error": code, "error_description": text}`; the second key only if there is a text. Database out of reach → 503 with `retry-after`, as the other sign-in routes answer. | A (all); apps/api/src/auth/auth-library-failures.ts:33-47 |
| L1 | Counted per caller address by the existing sign-in counters: `/oauth2/register` 15 in 900 s. (CON-30 and CON-32 add their rows.) | M:96; A:8428-8463 |
| L2 | The body limit of `/api/auth/*` applies (`apps/api/src/http/request-body-limit.ts:72`); the existing Rust layer already does it. | — |

## Access

All routes are public. A registered client has no right by itself: a person must sign in and agree (CON-30).

## Transactions and order

Registration: session → body checks → Q1 → transaction (client, link) → commit → R13. No signature or hash work inside the transaction.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- None of these tables has row security. The `oauthResource` row exists before `oauthClientResource` points at it (`resourceId` → `identifier`), the client row too. Keys: `oauthResource.identifier`, `oauthClient.clientId`, `(clientId, resourceId)`; use `ON CONFLICT DO NOTHING` on the first and the third.
- Deleting a client deletes links, tokens and consents by foreign key. R13 compares `createdAt` in SQL with `statement_timestamp()`.

## Build steps

1. `jws.rs` and `keys.rs` with tests against fixed vectors. 2. `redirect_uri.rs` as pure functions. 3. Repository and Q1. 4. `register.rs`. 5. `metadata.rs`, routers, mounts, the limit row. 6. Tests.

## Acceptance tests

**Must exist before the run:** tests 1, 2, 5 and 7. For test 1 the coordinator creates one `jwks` row with the TS server (test secret) and one token signed by it.

1. S1, S3: Rust opens the TS row, verifies the TS token, and signs a token that the public key in the row verifies.
2. S2, S5: empty table → one row is created, its private column contains no readable key, `/jwks` shows no `d`.
3. S6: each algorithm with a good and a changed signature; an ES256 key with `alg` RS256 is refused.
4. S7: each text.
5. R8, R9: a table of at least 25 addresses with the expected answer for `web` and `native`, among them `cursor://host/path`, `com.example.app:/cb`, `com.example.app://cb`, `http://localhost.:1/`, `http://127.1/`, `https://user@host/`, `http://LOCALHOST:99/cb`.
6. R6: inference for http loopback, https, private scheme, mixed.
7. R1–R7, R10: one request per text, with status and code.
8. R11, R12: the table has the hash, the answer the clear secret; a `none` client has neither; both scopes are saved although only one was asked.
9. R11: a failing link insert leaves no client row.
10. R13: 101 old rows → 100 go; rows with a consent, an owner or a web-address id stay.
11. Q1: a disabled resource row stays disabled after a restart; two starts at once → one row.
12. K0: a plain http web origin → every path 404.
13. P1–P3: documents compared with a file recorded from TS, apart from ES512 (see open points).

## Traps

- `scopes` is stored with both values even if the client asked for one; CON-30 checks against the stored list.
- The private column is a JSON string **of** the sealed text (with quotes). Parse it as JSON first.
- Do not normalise an address before R8: the host check for loopback uses the text as sent.
- Times in `oauthClient` are whole seconds.

## Open points

- `ring` has no P-521, so ES512 is neither accepted nor announced; TS announces it. A client that can only sign ES512 cannot use DPoP or a key sign-in. Adding a crate is the owner's decision.
- A change of the sign-in secret makes the stored private keys unreadable, as in TS. The operator then removes the row.
