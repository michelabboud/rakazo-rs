# ACC-4 · Personal API keys: the rules still missing

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 |
| Grade | **C** (sign-in): acceptance tests 1 to 4 exist before the run |
| Size | 4 procedures that mostly work; about 250 new lines without tests |
| Files you may create or edit | create `bins/api/src/rpc_api_keys_pg.rs`; edit `bins/api/tests/pg_api_keys.rs`, `crates/db/src/api_keys.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod rpc_api_keys_pg;` · `rpc_account_pg.rs` `dispatch`: `"apiKeys/create"`, `"apiKeys/list"`, `"apiKeys/revoke"`, `"apiKeys/settingsPage"` |

## Scope

`/rpc/apiKeys/create`, `/rpc/apiKeys/list`, `/rpc/apiKeys/revoke`, `/rpc/apiKeys/settingsPage`.

Not in it: using a key on `/api/v1` and its rate limit (public API tasks), `mcpClients/*` and `mcpConsent/*` (connections), confirming an identity (`/api/auth/identity-confirmation/*`, sign-in area, already on PostgreSQL).

## Today in Rust

`bins/api/src/rpc_account.rs:1366-1440` `dispatch_api_keys_pg` already mints, lists and revokes on PostgreSQL: the session row is locked (`PgAuthStore::lock_session_owner`), the count is read in the same transaction, the key is stored hashed. The list is already ordered newest first (`crates/db/src/api_keys.rs:130`). Reuse: `ApiKeyRepository`, `mint_api_key`, `api_key_dto`, `api_key_name`, `api_key_session_error`, `api_key_storage_error` (make them `pub(crate)`).

Differences from TS that this package removes: K3, K5, K6 below. K1 is settled in main before this package starts: take its code over unchanged into the new file, and do not write a second check.

## Tables

`api_keys`: `id`, `name`, `start`, `prefix`, `key` (hash), `referenceId` (the user), `createdAt`, `lastRequest` null, as in `ApiKeyRepository`. `verification`: read through the auth store. Nothing is sealed; the plain key is never stored.

## Behaviour

TS: **K** = `apps/api/src/bot-access/api-key-routes.ts`.

| Id | Rule | TS |
|---|---|---|
| K1 | `create` needs a recent identity confirmation of **this session**, read from the auth store: `AuthStore::has_recent_identity_confirmation(session_id, user_id, now_ms)`. Without it: 403, code `IDENTITY_CONFIRMATION_REQUIRED`, message `Confirm it's you`. The same for every account, however it was created. | K:88; `apps/api/src/auth/identity-confirmation.ts:10-27` |
| K2 | `name`: the rule of `api_key_name` (contract `ApiKeyNameSchema`). The name is checked before the confirmation. | `packages/contracts/src/account/account-rpc.ts:40` |
| K3 | Most keys an account may hold: `MAX_API_KEYS_PER_ACCOUNT`, blank = 50, else an integer from 1 to 2147483647; anything else stops the server start with `MAX_API_KEYS_PER_ACCOUNT must be an integer from 1 to 2147483647`. At the limit: 409 `CONFLICT`, `Delete a key before adding another`. | K:89-94; `apps/api/src/env.ts:383-388`; `packages/core/src/deployment/env-flag.ts:22-35` |
| K4 | The answer of `create` is the only one that holds the plain key (`key`); `lastRequest` is null. | K:95-100 |
| K5 | After a create and after a revoke: the `preferences` signal of the account (`rpc_account_pg::preferences_changed`). | K:96, 107 |
| K6 | `settingsPage` answers `{url}` = `API_KEYS_PAGE_PATH` resolved against the configured web origin. | K:75-77 |
| K7 | `revoke` of an id that is not one of the caller's keys: 404 `Not Found`. A second revoke: the same. A revoked key is refused by `/api/v1` at once. | K:102-109 |
| K8 | `list`: the caller's keys of all spaces, newest first, never the key or its hash. | K:78-85 |
| K9 | The security events `credential.created` and `credential.deleted` come from ACC-1's table; this package writes none. | `apps/api/src/auth/security-audit.ts:19-136` |

## Access

The signed-in person, for their own keys only, whatever their role in the space. `create` needs a browser or app session; a call that carries an API key has no session and gets 401. Another person's key id: K7.

## Transactions and order

`create`: name → confirmation (read on the pool) → `BEGIN READ COMMITTED` → `lock_session_owner` (user row, then session row) → count → insert → commit → signal. Because the user row is locked, two creates at the limit cannot both pass. `revoke`: one `DELETE`.

A confirmation that expires between its check and the commit still counts; TS behaves the same.

## Build steps

1. `rpc_api_keys_pg.rs`: move the PostgreSQL branch out of `rpc_account.rs` in meaning, not in place: the new file has its own four functions and calls the helpers listed above. Leave `dispatch_api_keys_pg` where it is; it is no longer reached, name it in the report so that the coordinator can delete it.
2. The limit of K3 is read once at start into `AccountPg` settings (`account_settings.rs` of ACC-3 when it is in main, else a `OnceLock` in this file) and not from the environment in each call.
3. Extend `pg_api_keys.rs`. Tests that create keys get their confirmation through the auth store's own function that records one, not through a raw insert. If the tests in main do so already, use their fixture. Keep every assertion they have, and those of tests 1 and 2 if they are there.

## Acceptance tests

`bins/api/tests/pg_api_keys.rs`:

1. Create without a confirmation: 403 with code and message of K1, no row, no signal, no event. For an account that signed up through the API and for one inserted directly. (K1)
2. With a confirmation of this session: 200. With one of another session of the same person: 403. With an expired one: 403. With one of another person on the same session id: 403. (K1)
3. Limit 2: two creates pass, the third is 409; two creates at the same moment with one place left: exactly one passes. (K3)
4. Revoke of another person's key: 404 and the key still works on `/api/v1`. Own key: 200, then 401 on `/api/v1`. (K7)
5. A `PgListener` sees `space-changes:preferences:<user>` once for a create and once for a revoke, none for a refusal. (K5)
6. `settingsPage` with `WEB_ORIGIN=https://example.test`: that origin and the path. (K6)
7. List after three creates: newest first, the JSON contains neither the plain key nor the stored hash. (K8, K4)
8. `MAX_API_KEYS_PER_ACCOUNT=0` and `abc`: the start is refused. (K3)
9. Signed out: 401 for all four.
10. After a restart the list is the same.

## Traps

- The confirmation belongs to the session, not to the account. `has_recent_identity_confirmation` takes both ids; pass the session id of the guard's `ActorContext.session_id`, and answer 401 when it is absent.
- Do not read the confirmation inside the transaction on a second pool connection: the pool has 4 connections in production and the account row is locked.
- The error object must carry the code in the same place as `rpc_bots2.rs:818-824` does, so that the apps open their dialog.

## Open points

- None. TS counts without a lock and can pass the limit by one under concurrency; Rust's lock stays.
