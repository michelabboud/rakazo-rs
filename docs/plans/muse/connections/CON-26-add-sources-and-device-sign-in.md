# CON-26 · Adding an MCP, API, GraphQL or skill source; presets, catalog search, device sign-in

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-14 (handler of `capabilities/install`, `capability_installs.rs`, DTO), CON-27, CON-10 (`configured_ids`), CON-1 |
| Grade | C — takes credentials and a sign-in |
| Size | about 1,100 new lines without tests |
| Files you may create or edit | `crates/core/src/source_presets.rs`, `crates/core/src/source_presets/logos.rs`, `crates/adapters/src/sources/{device_flow,catalog_search}.rs`, `crates/auth/src/device_flow_token.rs`, `crates/db/src/capability_installs.rs`, `bins/api/src/rpc_capability_sources_pg.rs`, `bins/api/tests/pg_capability_sources.rs`; in `bins/api/src/rpc_plugins_pg.rs` only the one line that answers other kinds |
| Shared lines | `crates/core/src/lib.rs`: `pub mod source_presets;` · `crates/auth/src/lib.rs`: `pub mod device_flow_token;` · `crates/adapters/src/sources/mod.rs`: two modules · `bins/api/src/lib.rs`, `app.rs`, `pg_procedures.rs`: `capabilities/sourcePresets`, `capabilities/catalogSearch`, `capabilities/deviceFlow/begin`, `capabilities/deviceFlow/poll` |

## Scope

The four procedures above and the branches `skill`, `mcp`, `api`, `graphql` of `capabilities/install`.

## Today in Rust

`bins/api/src/rpc_misc2.rs` (`seed_presets`, 445) has two invented presets and answers from memory; leave it for memory mode. `rakazo_contracts::integrations::McpSourcePreset` (640) is the wire type. `aes-gcm` is a dependency of `crates/auth`, not of `crates/adapters`: D2's two functions go into the new file `crates/auth/src/device_flow_token.rs`, next to `secret_seal.rs` whose use of the library is the pattern.

## Behaviour

`C` = apps/api/src/routes/capabilities.ts, `D` = apps/api/src/integrations/mcp-device-flow.ts, `K` = apps/api/src/integrations/integration-catalog.ts, `P` = packages/core/src/integrations/mcp-source-presets.ts, `N` = packages/adapters/src/integrations/installed-connectors.ts.

### Presets

| Id | Rule | TS |
|---|---|---|
| S1 | The list in the order of P with all ids, texts, addresses, logos, flags and the device sign-in of `github`, copied exactly. Three Google presets, `slack`, `github`, `linear` and `notion` are `featured`. | P:11-460 |
| S2 | Left out: a preset with `signInOrigins` if the web origin is not in the list and its host is not a loopback host (`postiz`); a preset with `replacedBy` if that provider is configured (`composio`). Neither field is part of the answer. | packages/core/src/integrations/integration-catalog.ts:18-29; C:108-112 |
| S3 | Logos of the Google presets come from the host table of CON-1 D5. | P:347-358 |

### Adding a source

| Id | Rule | TS |
|---|---|---|
| A1 | `organization: true` → BAD_REQUEST `Only plugins can be shared here.` Every kind but `skill`: `assert_tool_allowed` first (CON-1 P3). | C:338-340 |
| A2 | Source and credential are trimmed, an empty credential is none. A credential of 8 or more characters that appears in the source, or in any text, number or key of `config` → BAD_REQUEST `Put credentials only in the encrypted credential field`. | C:341-352; packages/core/src/messages/events.ts:761-786 |
| A3 | `config` as JSON longer than 2,000,000 characters → `Capability configuration is too large`. A credential with kind `skill` → `Credentials are only accepted for MCP, API, and GraphQL tool sources`. | C:353-365 |
| A4 | MCP and preset: a known `config.preset` gives the address (its `url`, else the typed one) and sign-in `none` (if `noAuth`) or `bearer`; stored `preset` is its id if it has a fixed `url`, else `custom`. Unknown or none → `custom`, sign-in as given. | N:79-96; C:366-377 |
| A5 | Then CON-27: `verify_mcp_install`, `prepare_api_install`, `prepare_graphql_install`; a `SetupError` is BAD_REQUEST with its text. | C:366-401 |
| A6 | One transaction: secret row kind `connector` of the person without a space (only with a credential); install row in this space, `allSpaces` true, `name` trimmed, `version` `1.0.0`, `digest` = `sha256:` + hex of SHA-256 of the JSON `{kind, source, config}`; except for `skill`: `allow_connected_tool("capability:<id>")`. | C:114-168 |
| A7 | Answer: install DTO of CON-14 with `availability` and `secretConfigured`. | C:169-181 |
| A8 | Adding the same source twice gives two installs. | no check in C:114-168 |

### Public catalog

| Id | Rule | TS |
|---|---|---|
| K1 | Base address: `INTEGRATIONS_CATALOG_URL`, else `https://integrations.sh` if `usePublicCatalog`; none → `{enabled: false, results: []}`. | C:309-321 |
| K2 | Empty query → `[]` without a request. Else GET `<base>/api/search?q=<query>&limit=8`, 5 s, no redirects, 1,000,000 bytes. A base set by the operator may be a private address and use http: this request uses an ordinary client, without the address check, and sends no credential. | K:16-47 |
| K3 | Failures are SERVICE_UNAVAILABLE: `Integration catalog search failed` · `Integration catalog redirects are not allowed` · `Integration catalog returned HTTP <n>` · `Integration catalog returned an invalid response` · `Integration catalog response is too large`. | K:8-14, 44-108 |
| K4 | The first 8 results and 24 surfaces each are cleaned as at the cited lines; broken ones are left out. `auth`: `none`; `oauth` only for an MCP surface with https; a header text `Authorization: Bearer …` → `bearer`; another header → its name; oauth, bearer, token, mixed or only a note → `bearer`; else null. | K:110-181 |

### Device sign-in (RFC 8628)

| Id | Rule | TS |
|---|---|---|
| D1 | `begin`: `assert_tool_allowed`; a preset of S2 with fixed `url` and `deviceFlow`, else NOT_FOUND `Device sign-in is not available for this app.`; no key → SERVICE_UNAVAILABLE `Device sign-in is not configured.` | C:251-268 |
| D2 | `sessionToken` = base64url (no padding) of nonce 12 · tag 16 · ciphertext, AES-256-GCM over the JSON `{presetId, deviceCode, expiresAt}`; associated data `<user id>:<space id>`; key = SHA-256(`S` + byte 0 + `mcp-device-flow-key`) with `S` = hex of HMAC-SHA256(auth secret, `mcp-device-flow`). Nothing is stored in the database. Byte-equal to TS, so a sign-in started there can end here. | D:33-68, 103-111; packages/core/src/node/aes-gcm.ts:8-20; apps/api/src/router.ts:327 |
| D3 | Request: POST form `client_id`, `scope`; 15 s; `accept: application/json`. Not 2xx: SERVICE_UNAVAILABLE `Could not start <name> sign-in.` Answer needs `device_code`, `user_code`, an https `verification_uri`; `expires_in` default 900, `interval` default 5, both also as text; else `<name> returned an unexpected sign-in response.` | D:17-23, 71-118 |
| D4 | `poll`: token not readable for this person and space → BAD_REQUEST `Invalid sign-in session.`; expired → `{status: "expired"}` without a request; preset gone → NOT_FOUND `This integration is not available.` | D:129-144; C:269-284 |
| D5 | POST form `client_id`, `device_code`, `grant_type` = `urn:ietf:params:oauth:grant-type:device_code`; the status code is not looked at. Not readable → SERVICE_UNAVAILABLE `Could not verify <name> sign-in.`; `authorization_pending` → pending, `slow_down` → slow_down with `interval` if given, `expired_token` → expired, `access_denied` → denied, other errors → `Could not complete <name> sign-in.` | D:145-179 |
| D6 | With a token: A4 with the preset, `verify_mcp_install`, A6 with the preset's name; answer `{status: "connected", install}`. | C:285-307 |

## Access

Every procedure needs a member of the space. Only the person of D2 in the same space can finish a sign-in.

## Transactions and order

All requests and sealing are before the transaction of A6. After D6's token was received, a failure of the check or of the transaction loses it; the person starts again. Never log it.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- As CON-14: secret and install in one transaction, `capability_installs` has no `updatedAt`, its `secretId` has no foreign key. Availability in further spaces makes it a `rakazo_db::system_tx`; otherwise `Tenant`.
- Restricted login test: one source per kind, for a person.

## Build steps

1. Presets. 2. Catalog search. 3. `persist` in `capability_installs.rs` and the branches of install. 4. Device sign-in with a clock parameter. 5. Handlers.

## Acceptance tests

Must exist before the run: 2–4, 7, 8.

1. Presets equal a JSON file written from TS, for the web origins `https://app.rakazo.com`, `http://localhost:3000` and a third one, with and without composio. The coordinator writes the file. (S1, S2)
2. Credential in source, in a nested key of `config`, as a number; 7 characters are accepted. (A2)
3. Limited space: not its owner → refused before any request; its owner → the key is added. (A1, A6)
4. Install of each kind: rows, secret opened again equals the credential, no credential in `config`, answer or log. (A6, A7)
5. Preset with fixed address and a typed other address: the fixed one is used; `executor` uses the typed one and is stored as `custom`. (A4)
6. Catalog: each text of K3, 9 results, the auth table. (K2–K4)
7. Device token: opened by the same person in the same space; not by another person, in another space, or with one changed byte; a token sealed by TS (fixed test key) opens. (D2, D4)
8. Full device sign-in against a local server: pending, slow_down, then token → install; each error; a 400 answer with `authorization_pending` is pending. (D3–D6)

## Traps

- GitHub answers polls with status 200 and an `error` field, others with 400: D5 looks only at the body.
- `serde_json` sorts keys, so `digest` differs from TS for the same source. It is only shown, never compared, for these kinds.

## Open points

- None.
