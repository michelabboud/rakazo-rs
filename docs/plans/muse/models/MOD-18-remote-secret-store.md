# MOD-18 · The optional remote store for saved secrets (Infisical)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-3; after all packages that write `secrets`, `vault_credentials` or other columns listed there |
| Grade | **C** secrets in another service. Tests by Ari or Opus before the run |
| Size | 0 procedures · about 700 new lines |
| Files you may create or edit | new `crates/adapters/src/secret_store_infisical.rs`, new `crates/adapters/tests/secret_store_infisical.rs`; `crates/db/src/secrets/cascade.rs` (new) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod secret_store_infisical;` · `bins/api/src/main.rs` and `bins/worker/src/main.rs`: build the remote store when `SECRET_STORE=infisical` and hand it to `SecretStore::with_remote` |

## Scope

The client that keeps secret values in an Infisical project when the operator sets `SECRET_STORE=infisical`, its configuration, and the cleanup of remote entries when a parent row (user, Space, bot, organization) is deleted.

Not here: moving existing values between the two stores (TS `secret-migration.ts`, an operator command). Without this package a server with `SECRET_STORE=infisical` must refuse to start, not run half.

## Today in Rust

Nothing. `open_secret` returns `RemoteReference` for `infisical:` texts; MOD-3 has the trait `RemoteSecrets`.

## Tables

None of its own. References are `infisical:v1:rakazo_<24 hex>_<uuid>`.

## Behaviour

TS: `F` = `packages/adapters/src/secrets/secret-store-factory.ts`, `I` = `packages/adapters/src/providers/secret-store/infisical/infisical-secret-store.ts`, `S` = `packages/adapters/src/secrets/secret-persistence.ts`.

| Id | Rule | TS |
|---|---|---|
| R1 | Settings: `SECRET_STORE` empty or `encrypted` → none; another word than `infisical` → start error `Unsupported SECRET_STORE`. Required: `INFISICAL_URL`, `INFISICAL_FOLDER`, `INFISICAL_CLIENT_ID`, `INFISICAL_CLIENT_SECRET`, `INFISICAL_PROJECT_ID`, `INFISICAL_ENVIRONMENT`; missing → `Missing {NAME}`. | `F:19-61` |
| R2 | The URL is http or https without user, password, query or fragment, else `Invalid INFISICAL_URL`; plain http only for loopback or with `INFISICAL_ALLOW_INSECURE_HTTP=true`, else `INFISICAL_URL requires HTTPS or INFISICAL_ALLOW_INSECURE_HTTP=true`. The folder starts with `/`, else `INFISICAL_FOLDER must start with /`. | `F:30-52` |
| R3 | Sign in: `POST /api/v1/auth/universal-auth/login` with client id and secret; keep the token until 30 s before its end; one sign-in at a time for all callers. A caller that gives up does not cancel it. | `I:274-295, 304` |
| R4 | Key of an entry: `rakazo_` + first 24 characters of the record id's digest + `_` + a new uuid. Every read and delete checks that the key belongs to the given record id; if not → not found, without a request. | `I:138-149, 172-174` |
| R5 | Write `POST /api/v4/secrets/{key}` with project, environment, folder, `type: shared`, value. If it fails, delete the key again (2 s, best effort), then report the failure. An `ephemeral` value is refused. | `I:165-198` |
| R6 | Read `GET /api/v4/secrets/{key}` with `expandSecretReferences=false`, `includeImports=false`. A missing value field is "unavailable". Concurrent reads of one reference share one request. | `I:158-164, 199-251` |
| R7 | Values are kept in memory 30 s, at most 256, oldest first out. A delete or a change drops the entry; a read that was running at that moment is repeated. | `I:40-137, 228-251` |
| R8 | Delete: not found counts as done. | `I:253-267` |
| R9 | 15 s per call; up to 3 attempts only after 429 or 5xx, waiting `Retry-After` if it is at most 5 s, else 100 ms × 2^attempt; a longer `Retry-After` is an error at once. 401 → sign in again once. Answer limit 1 MiB. | `I:35-37, 296-323, 333-409` |
| R10 | 404 is "not found" only when the message matches `Secret … not found`; any other 404 is a wrong project, environment or folder and therefore "unavailable". | `I:362-373` |
| R11 | At start: sign in and read the key `rakazo_start_check`; "not found" is fine; anything else logs a warning without details and the server goes on. | `I:74-86` |
| R12 | Parents: before a user, Space, bot or organization is deleted, in that transaction, before the `DELETE` of the parent, lock and read (system context) the references of the rows that go with it and queue their cleanup: `secrets`, `vault_credentials` (not for a bot), `bot_secrets`, `messaging_installations`; for a user also `payment_wallets`; for a Space or organization also `purchases`. The rows themselves go by foreign key: no `DELETE` for them here. An organization means all its Spaces. More than 20 remote references: the worker does them, else try at once after the commit. | `S:41-42, 187-208, 255-348` |

## Access

Server configuration only.

## Transactions and order

As MOD-3. The remote write happens before the transaction, with the write-ahead job.

## Build steps

1. Settings (pure), 2. client with an injected clock and base URL, 3. `cascade.rs`: `pub async fn record_parent_cleanup(tx, &SecretStore, Parent, ids: &[String]) -> Result<Vec<Cleanup>>`, and a list in the final report of every Rust place that deletes one of the four parents and must call it (search `DELETE FROM spaces`, `bots`, `"user"`, `organization`). Do not edit those places; the coordinator assigns them.

## Acceptance tests

`crates/adapters/tests/secret_store_infisical.rs` with a local HTTP server:
1. Every start error of R1 and R2. 2. Two reads at once: one sign-in, one request. 3. A reference with another record id: not found, no request. 4. 429 with `Retry-After: 1` then 200; with `Retry-After: 60` error after one request; 500 three times → unavailable. 5. 401 once then 200. 6. 404 with the two messages. 7. A failed write is followed by a delete. 8. Cache: second read within 30 s without a request, after 31 s with one, after a delete with one. 9. A delete during a read: the old value is not returned from the cache afterwards. 10. Database: deleting a Space with a secret, a vault item and a purchase queues three jobs (five columns) and the rows are gone; a rollback queues none and keeps them. The same for a user, a bot and an organization with two Spaces. 11. No log contains a value, a token or the client secret.

## Traps

- `expiresIn` is in seconds.
- Do not log the URL of a request: it has the key name.
- The operator's address may be private; `safe_http` must not be used here, the address is operator configuration.

## Open points

- Only worth running when a deployment uses `SECRET_STORE=infisical`. I could not see from the code whether one does. Until it runs, MOD-3's start check must refuse that setting.
