# ORG-25 · Password managers: the protocol, the connections, pairing

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-3 (`SecretStore`), MTG-1 (`assert_lease_held`), ORG-1 (`security_events::record`), ORG-16 (vault rows, `lock_vault`, opening values), ORG-17 (identity confirmation is used the same way) |
| Used by | ORG-29 (reading the list of items, logins), ORG-26 (filling in a run) |
| Grade | **C** (a pairing key; the rules decide where passwords come from). Before the run Ari or Opus writes `crates/auth/tests/provider_protocol.rs` (the vectors) and `bins/api/tests/pg_provider_connections.rs`. Deep review after the run |
| Size | 3 procedures and `disconnect`; about 1,000 new lines without tests |
| Files you may create or edit | create `crates/auth/src/provider_protocol.rs`, `crates/core/src/provider_transport.rs`, `crates/adapters/src/provider_transport.rs`, `crates/db/src/vault/providers/{mod,origins,store,client,forget}.rs`, `bins/api/src/rpc_providers_pg.rs`; edit `crates/contracts/src/bots_credentials.rs` (only C1 to C5) |
| Shared lines | module lines in the `lib.rs` of `auth`, `core`, `adapters`, `bins/api` and in `crates/db/src/vault/mod.rs` · `bins/api/src/rpc_registry_fill.rs` 292 to 317: the seven routes choose the PostgreSQL handler by mode · `bins/api/src/pg_procedures.rs`: `credentialProviders/status`, `connect`, `createPairing`, `disconnect` |

Below `packages/adapters/src/credential-providers/`: **X** = `external-credentials.ts`, **S** = `credential-provider-store.ts`, **Y** = `provider-logins-sync.ts`. **R** = `apps/api/src/routes/credential-providers.ts`, **C** = `packages/contracts/src/bots/external-credentials.ts`. The protocol in words: `docs/external-credentials.md`. Test vectors: `packages/adapters/src/credential-providers/ecp1-vectors.json`; copy the file to `crates/auth/tests/data/`.

## Scope

A person connects the small server beside their own password manager. Signing and checking its messages, keeping the connection, making a pairing key, removing the connection; `/rpc/credentialProviders/status`, `connect`, `createPairing`, `disconnect`.

Not in it: reading the list of items, `sync`, `logins`, `saveLogin`, and the refresh that TS runs first in `status` (ORG-29 adds that call); filling a page (ORG-26). Until ORG-29 is in main `status` answers what is stored.

## Today in Rust

- Memory only: handlers in `rpc_registry_fill.rs`. No client for the protocol, no setting for allowed servers.
- `crates/contracts/src/bots_credentials.rs` has all types. C1 to C5 list where it accepts other values than TS.
- `crates/auth` has `hkdf`, `hmac`, `sha2`, `aes-gcm`, `base64`, `getrandom`, `url`. `crates/adapters` has `reqwest` and depends on `core`, not on `auth` or `db`; `crates/db` depends on `auth` and `core`. That is why the trait of the transport is in `core`.

## Tables

`secrets` only: `id` (24 hex), `userId`, `spaceId` **null**, `kind`, `ciphertext`, `createdAt`. Kinds: `credential-provider:<connection>`, `credential-provider-catalog:<connection>`, `credential-provider-mirror:<space or nothing>`. The sealed values are JSON, the same as in TS:

- connection: `{v:1, label, origin, key?, createdAt, revokedAt?}`; `key` = 32 bytes base64url; times as ISO text with milliseconds;
- catalog: `{keyId, syncedAt|null, triedAt, items[], saves?:true}`;
- mirror: `{mark}`.

## Behaviour: contracts

| Id | Rule | TS |
|---|---|---|
| C1 | `ExternalLoginReference` refuses unknown keys, and so does `ProviderField`; `code` and `auto` are `true` or absent, `false` is refused. Field labels are checked too and kept trimmed. | C:21-24, 35-46 |
| C2 | Lengths in UTF-16 units. `urls`: at most 20, each at most 2,048. `revision` ≥ 0. | C:75-83 |
| C3 | `item_https_sites`: each address through the URL parser; only `https:`; origin form (host in lower case, no default port); no repeats; order kept; unreadable ones skipped. | C:87-94 |
| C4 | `connect` input: `label` trimmed 1 to 64, `origin` at most 2,048, no other keys. `saveLogin` input: `title` and `note` trimmed before the limit counts. | C:148-174 |
| C5 | A value whose JSON is an object with the key `external` **is** a provider login, also when the reference is invalid. | C:49-55 |

## Behaviour: the protocol (pure, `provider_protocol.rs`)

| Id | Rule | TS |
|---|---|---|
| X1 | Keys: HKDF-SHA-256, 32 bytes. Request key: info `ecp1 req`, empty salt. Answer key: `ecp1 res`, empty salt. Value key of one request: `ecp1 enc`, salt = the 16 raw bytes of its nonce. Key for a new login: `ecp1 save`, the same salt. | X:41-65 |
| X2 | base64url without padding; text that does not encode back to itself is refused. | X:54-58 |
| X3 | Signed text of a request: `req`, method, path, time, nonce, hex SHA-256 of the body, joined with line feeds. Signature: HMAC-SHA-256 with the request key, lower-case hex. | X:71-83 |
| X4 | Signed text of an answer: `res`, the request's nonce, status, hex SHA-256 of the body's bytes; HMAC with the answer key. Compare in constant time. | X:85-94, 234-238 |
| X5 | Value: base64url of 12 bytes IV, sealed text, 16 bytes tag; AES-256-GCM; associated data `kind`, connection, item, origin, nonce joined with line feeds. Kinds `catalog`, `fill`, `code`, `save`. Shorter than 28 bytes: refused. | X:96-100, 135-149 |
| X6 | New login: the same form with the key of `ecp1 save` and associated data `save-req`, connection, origin, request id. | X:102-120 |
| X7 | Pairing text: `ecp1.<connection>.<user>.<key base64url>`. A user id must match `^[A-Za-z0-9_-]{1,128}$`. | X:151-159 |
| X8 | Address of a server: `http` or `https`, no user, password, query, fragment or path; kept as origin. | X:165-172 |

## Behaviour: one request (`client.rs`)

| Id | Rule | TS |
|---|---|---|
| Q1 | Headers `x-ecp-connection`, `x-ecp-ts` (milliseconds), `x-ecp-nonce` (16 random bytes base64url), `x-ecp-sig`; for POST also `content-type: application/json`. Paths `/v1/health`, `/v1/catalog`, `/v1/fill`, `/v1/code`, `/v1/save`. The body may be made from the nonce. | X:245-269 |
| Q2 | No redirect is followed. 10 seconds for everything. At most 65,536 bytes of answer. | X:21-22, 273-283 |
| Q3 | Status other than 200: 403 → `Refused`, else `Unavailable`. No answer: `Unavailable`. | X:284-286, 311 |
| Q4 | At 200 in this order: signature; JSON; `v` = 1, `connectionId`, `userId`, `nonce` equal to the request's, `status` = `ok`; then the value is opened. Anything wrong: `Invalid`. | X:287-311 |
| Q5 | If the caller cancelled, the cancellation is the result, not an error of Q3. | X:307 |
| Q6 | One log line `credential_provider.request` with connection id, path, outcome, milliseconds. Outcome: `ok`, `invalid`, `unauthorized` (401), `not_available` (403), `rate_limited` (429), `unavailable` (5xx), `other`, `network`. Nothing else is logged. | X:225-232, 312-319 |
| Q7 | Public error for a server that could not be read: 503, code `PROVIDER_UNREACHABLE`, "The provider didn't answer. Check that it is running and paired." | X:214-223 |

## Behaviour: which servers

| Id | Rule | TS |
|---|---|---|
| O1 | Setting `RAKAZO_CREDENTIAL_PROVIDER_ORIGINS`, read once at start by API and worker. Entries separated by commas or white space: `<origin>` (everybody) or `<origin>@<user>+<user>`. The `@` counts only after the `://` part. An unreadable entry is skipped with one warning without its text. | X:174-203 |
| O2 | `origins_for(user)`: the allowed origins in order, each once. Empty: the feature is off for this person. | X:179-203 |
| O3 | This address is chosen by the operator and may be private. It is the only outside call of this area that does not go through `safe_http`; the transport accepts only an origin that O2 gave. | X:161-172 |

## Behaviour: rows

| Id | Rule | TS |
|---|---|---|
| S1 | Reading: newest row of the kind; opened by `SecretStore::load` with the row id; JSON of the shape above, unknown keys ignored. Not readable as this shape: one warning with the kind's first part, and "not there". An error of the store itself is an error. | S:55-82 |
| S2 | Writing replaces: seal first with a new id, then one transaction: lease check if given → for a new connection the lock and count of S3 → lock of the kind → delete old rows of the kind → insert. After the commit the store forgets the replaced values, failures logged only. A failed transaction: the new value is cleaned up (MOD-3 `clean_up_unsaved`). | S:89-143 |
| S3 | Locks: `pg_advisory_xact_lock(hashtext(<text>))` with text = `credential-provider:` + user for the count, then text = kind + user. Two or more different connections: 400 "Disconnect a provider first; up to 2 can be connected." | S:114-128, 186-204 |
| S4 | Saving an existing connection while its row is gone: 404 "Provider not found". | S:131, 206-223 |
| S5 | `list_connections`: in order of `createdAt`, each id once, unreadable ones left out. An id that breaks `^[A-Za-z0-9_-]{1,64}$` is not there. | S:159-184 |
| S6 | Usable key: present, not `revokedAt`, 32 bytes. | S:226-230 |
| S7 | A catalog counts only if its `keyId` = base64url of SHA-256 over the **text** of the connection's key (empty text without one). | S:233-250 |

## Behaviour: procedures

| Id | Rule | TS |
|---|---|---|
| P1 | `status`: `{available, origins, connections}`. With no allowed origin: `available` false, `origins` empty, stored connections are still listed. | R:128-139 |
| P2 | Connection in answers: `id`, `label`, `origin`, `paired` (S6), `allowed` (its origin is in O2), `createdAt`, `syncedAt` or null, `items` (S7, else empty). | R:46-61, 99-105 |
| P3 | `connect`: O2 empty → 404 "Provider logins aren't available here."; the trimmed address (X8) not in O2 → 400 "This provider isn't available here."; user id breaks X7 → 400 "This account can't pair a provider."; then S3. Id: `c` + 12 random bytes base64url. Event `credential.created` with `{procedure: "credentialProviders.connect", kind: "credential_provider", connectionId}`. Answer P2. | R:140-167 |
| P4 | `createPairing`: O2 empty → as P3; identity confirmation of this session (403 `IDENTITY_CONFIRMATION_REQUIRED`, as ORG-17 V1) → own connection, else 404 "Provider not found" → its origin not allowed or `revokedAt` set: 400 "This provider isn't available here." → 32 random bytes, S4 → event `credential.changed` with this procedure → `{pairing}` (X7). The text is answered once; it is in no row, log or event. | R:168-200 |
| P5 | `disconnect`: works without O2. Own connection, else 404 → delete the rows of connection and catalog → F1 → event `credential.deleted` → `{ok: true}`. | R:212-231 |
| F1 | `forget_connection_logins(user, connection)`: in **all** vaults of the person, every login whose value is a reference to this connection with `auto: true` is deleted, if its row still has the sealed text that was read (vault lock of ORG-16). Other logins stay. Unreadable ones are skipped with a warning. Limits and bot choices of the rows go with them. If one was removed: signal `vault` to the scope of this person. | Y:399-434 |

## Access

The signed-in person, for their own rows: `userId` in every statement. Space and role play no part. An API key has no session, so it cannot make a pairing.

## Transactions and order

Network calls only outside transactions. Kind locks are taken after the lease row and after the count lock. F1: one transaction per login.

## Build steps

1. Contracts C1 to C5 with tests. 2. `provider_protocol.rs` against the vectors. 3. `core/provider_transport.rs`: `trait ProviderTransport { fn send(&self, request: SignedProviderRequest) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, TransportError>> + Send + '_>> }`, request `{method, url, headers, body}`, response `{status, signature, body}`; the `reqwest` implementation in `adapters` with Q2. 4. `client.rs`: `call(transport, &Pairing, ProviderCall, cancel)`. 5. `origins.rs`, `store.rs`, `forget.rs`. 6. Handlers and mount. The other three routes answer 501 as today in PostgreSQL mode until ORG-29.

`Pairing`, `StoredConnection` and every opened value get a `Debug` without key and value.

## Acceptance tests

1. Every entry of the vector file: request, answer, sealed values, the fixed error bodies. (X1 to X6)
2. Answers with one changed byte in body, signature, nonce, user, connection, `v`, `status`; status 403, 401, 429, 500; redirect; 65,537 bytes; no answer for 10 s (paused clock): the right class and one log line without other data. (Q2 to Q6)
3. O1 as a table: two separators, bound entry, entry with a path, with a password, with a port, upper-case host.
4. Connect, `restart()`, `status`; the table holds no label and no key in plain text. (S1, P1 to P3)
5. A connection row written by TS (fixture sealed with the test key) is listed and can be paired again. (S1)
6. Two connects at the same time with one free place, 20 rounds: one succeeds. (S3)
7. Pairing: without confirmation 403; text has the four parts; a second pairing gives another key and a stored catalog no longer counts. (P4, S7)
8. Pairing while another request disconnects: 404 and no row comes back. (S4)
9. Disconnect removes logins with `auto` in the account's vault and in a space's vault, keeps a login the person saved, sends one signal. (F1)
10. Origin removed from the setting: `allowed` false, pairing refused, disconnect works. (P4, P5)
11. Another member, an organization owner, an API key, signed out: nothing seen, nothing changed. (Access)

## Traps

- `kind` prefixes: `credential-provider:` is not a prefix of the two others. Use the colon.
- S7 hashes the base64url text, not the 32 bytes.
- `hashtext` gives a 32-bit number and is the one-argument lock. Another form does not exclude a TS server.
- The status in the signed answer text is the number 200, not the HTTP line.

## Open points

None.
