# MOD-3 · Saved secrets: one store for sealed values, and the job `secret.cleanup`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | `crates/db/src/system_tx.rs` (ORG-1, build step 1). If the file is not there yet, build exactly that step first, as its own commit, from the text of ORG-1; ORG-1 then skips it. Add `pub mod system_tx;` to `crates/db/src/lib.rs` |
| Grade | **C** every saved key passes through here. The tests below are written by Ari or Opus before the run |
| Size | 1 job · about 750 new lines |
| Files you may create or edit | new `crates/db/src/secrets/{mod,store,cleanup,holders}.rs`; `crates/db/src/system_tx.rs` only as said under "Depends on"; `crates/db/src/queue.rs` (only: new `pub async fn cancel_in(tx, replace_key)` next to `cancel`, and `enqueue_in` becomes `pub`); new `bins/worker/src/secret_cleanup_pg.rs`; new `crates/db/tests/pg_secrets.rs`, `bins/worker/tests/pg_secret_cleanup.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod secrets;` · `bins/worker/src/main.rs`: `mod secret_cleanup_pg;` and, beside the other PostgreSQL-only handlers (lines 154-169), `secret_cleanup_pg::register(&mut dispatcher, &pool, &secret_store);` which replaces the in-memory handler of `dispatch.rs:232-257` in PostgreSQL mode |

## Scope

A store that seals and opens values with the server's key and knows references to a remote store; the rules for dropping a value when nothing refers to it any more; the durable job `secret.cleanup` for all ten kinds of record.

Not here: the remote store itself (MOD-18; until then a remote reference is a clear error); the rows that hold references (each area writes its own); `messaging.credential-cleanup` and the `connection.*` jobs (messaging and connections areas).

## Today in Rust

- `crates/auth/src/secret_seal.rs`: `seal_secret`, `open_secret`, `SecretSealError`. Same format as TS, checked with TS fixtures. Use them; do not write a second format.
- `bins/worker/src/cleanup.rs`: `SECRET_CLEANUP_TASK`, `SECRET_CLEANUP_KINDS`, `SecretCleanupPayload`, the two time constants (30 s and 5 min). Reuse these. `SecretStore` there is an in-memory list for memory mode; leave it and its tests.
- `crates/db/src/queue.rs`: `Job`, `PgJobQueue::enqueue`, `cancel` (396).
- Other areas call `seal_secret` directly today. They may keep doing so for values they store inline; nothing here breaks that.

## Tables

- `secrets`: `id` TEXT PK, `userId` TEXT?, `organizationId` TEXT?, `spaceId` TEXT?, `kind` TEXT, `ciphertext` TEXT, `createdAt`. The row's id is the associated data of the seal.
  - Checks: either `organizationId` alone, or `userId` with an optional `spaceId`; `spaceId` is null for the kinds `model` and `voice`. Both are caller errors: return an internal error, never retry.
  - A secret goes with its user, Space or organization. Deleting a secret also deletes its `agent_secrets` and `space_memory_configs` rows and clears `mcp_servers."secretId"` and `pages."shareSecretId"`; connections of models and voices have no foreign key to it, so S16 stays code.
  - Row security: kinds that start with `run-login:`, `run-code:`, `run-code-spent:` or `run-secret:` can be hidden even from the system context unless the settings of `LOCAL_SETTINGS_SQL` (`crates/db/src/row_security.rs`) are set. ORG-1's `system_tx::begin` sets them; `is_held` and `attempt` always read through it: a hidden row must not count as "not held".
- Columns that can hold a reference (read only here): `bot_secrets.ciphertext`, `deployment_settings."computerProviderCipher"`, `deployment_settings."deploymentModelCredentialCipher"`, `integration_provider_configs.ciphertext`, `messaging_installations.ciphertext`, `payment_wallets.ciphertext`, `purchases."cardCiphertext"`, `purchases."requestCiphertext"`, `purchases."tokenCiphertext"`, `secrets.ciphertext`, `vault_credentials.ciphertext`. Source: `packages/adapters/src/secrets/secret-holder-columns.json`.

## Behaviour

TS paths are below `packages/adapters/src/secrets/`.

| Id | Rule | TS |
|---|---|---|
| S1 | `put`: without a record id a new one of 24 hex characters (12 random bytes). The value is sealed with the record id; the sealed text is at once the reference and what the row stores. | `secrets.ts:97-117` |
| S2 | `load`: opens with the record id of the row that holds it. A wrong id, a wrong key or damaged text is a *permanent* error, told apart from a store that does not answer (*temporary*). | `secrets.ts:72-78, 137-154` |
| S3 | A reference that starts with `infisical:` without a configured remote store is a temporary error with the text of TS; log it once per process, without the reference. | `secrets.ts:140-148` |
| S4 | Keys derived for opening are kept for the most recent reads (a small bounded cache by salt). Sealing and opening run in `spawn_blocking`. | `secrets.ts:136-174` |
| S5 | `ephemeral` values are always sealed locally, also when a remote store is configured. | `secret-store-factory.ts:128-137` |
| S6 | `is_remote(ref)`: only a reference of the configured remote store (`infisical:v1:`). A sealed text is never remote. | `secret-store-factory.ts:154-156` |
| S7 | Dropping a value: in the transaction that removes or replaces the reference, for a *remote* reference only, add a job `secret.cleanup` due 15 s later. For a sealed text nothing is queued: a sealed value must never be copied into a job. | `secret-cleanup.ts:39-40, 182-184, 223-234` |
| S8 | Job key `secret.cleanup:` + the digest of the reference (TS `credentialDigest`: open `credential-digest.ts`); 20 attempts; payload `{kind, recordId, ref}`. One key for one reference. | `secret-cleanup.ts:166-180` |
| S9 | After the commit: try the delete at once (10 s). Success cancels the job. A failure is logged with the kind only and the job is made due now. The caller's result never changes. | `secret-cleanup.ts:268-300` |
| S10 | Held check before every delete: read as the system (all Spaces). If the record still holds the same reference: do nothing. For the kind `secret_tables` a held reference also leaves the job in place. | `secret-cleanup.ts:186-221, 293-295` |
| S11 | The held reference per kind: `secret_row` → `secrets` by id; `secret_tables` → any row of `secrets`, `bot_secrets`, `vault_credentials`, `integration_provider_configs`; `store_write` → any of the eleven columns, in one query; `messaging_installation` → by id; `deployment_computer_provider` and `deployment_model` → the row `default`; `purchase_request` → `purchases` by `operationKey` = record id without the prefix `purchase-request:`; `purchase_card` and `purchase_token` → by id without `purchase-card:` / `purchase-token:`; `payment_wallet` → by `userId` without `payment-wallet:`. | `secret-cleanup.ts:54-164` |
| S12 | The remote store answers "not found": the cleanup is done; log a warning with the kind. | `secret-cleanup.ts:210-221` |
| S13 | The job: a failure is logged with its kind and returned as an error, so the queue repeats it. A malformed payload or unknown kind is dropped with a warning (as the in-memory handler does today). | `secret-cleanup.ts:327-338` |
| S14 | Write ahead (remote only): before the remote write, queue `store_write` due in 5 min 30 s. If that cannot be queued, the write is refused. The transaction that saves the row cancels the job in itself (`cancel_in`), only for a row that now holds the reference. If that transaction rolls back, the job must exist again. | `secret-cleanup.ts:340-403` |
| S15 | A value written but never saved (the save failed): queue the cleanup, then try the delete at once. | `secret-cleanup.ts:302-317` |
| S16 | A shared `secrets` row of a model or voice connection is deleted only when no other `user_model_credentials` or `user_voice_credentials` row has the same `secretId`. | `packages/db/src/encryption/credential-secrets.ts:10-35` |

## Access

No procedure. `load` returns plaintext to server code only. The held check is the only read across Spaces; it returns yes or no, never a value.

## Transactions and order

1. A save: seal (no transaction) → [remote: write ahead, remote write] → transaction: insert the new row, point the owner to it, delete the old row if S16 allows, S7 for the old reference, `cancel_in` for the new one → commit → S9 for the old one.
2. No remote call inside a transaction.
3. `cancel_in` belongs to the saving transaction, not after it: a cancel after the commit can remove the job that another save just queued for the same reference.

## Build steps

1. `store.rs`:
   ```rust
   pub struct SecretText(Zeroizing-like newtype with a Debug that prints "[secret]");
   pub struct StoredSecret { pub id: String, pub reference: String }
   pub enum SecretError { Unreadable, Unavailable, NotFound }
   pub trait RemoteSecrets: Send + Sync { put / load / delete as boxed futures, fn owns(&self, reference: &str) -> bool }
   pub struct SecretStore { … }   // Clone, cheap
   impl SecretStore {
       pub fn from_process_env() -> Result<Self, SecretConfigError>;      // ENCRYPTION_KEY; SECRET_STORE other than empty or "encrypted" needs `with_remote`
       pub fn with_remote(self, remote: Arc<dyn RemoteSecrets>) -> Self;
       pub async fn put(&self, pool: &PgPool, plaintext: &str, options: PutOptions) -> Result<StoredSecret, SecretError>;
       pub async fn load(&self, reference: &str, record_id: &str) -> Result<SecretText, SecretError>;
       pub fn is_remote(&self, reference: &str) -> bool;
   }
   ```
2. `holders.rs`: `pub enum CleanupKind` (ten values, the TS names), `pub async fn is_held(pool, &Cleanup) -> Result<bool, DbError>`. Table and column names are constants in this file; no name comes from a payload.
3. `cleanup.rs`: `record_in(tx, &store, &Cleanup)`, `finish(pool, &store, Cleanup)` (never fails), `clean_up_unsaved(pool, &store, Cleanup)`, `saved_in(tx, &store, reference)`, `attempt(pool, &store, &Cleanup)`, `delete_unreferenced_credential_secret(tx, kind, credential_id, secret_id)`.
4. `secret_cleanup_pg.rs`: the handler, over `attempt`. Check: the worker starts in memory mode without a change.

## Acceptance tests

`crates/db/tests/pg_secrets.rs` and `bins/worker/tests/pg_secret_cleanup.rs`, `#[ignore = "requires TEST_DATABASE_URL"]`, with a fake `RemoteSecrets` that counts calls and can fail or wait. Fixtures insert parents first (user, organization, member, Space, bot, then the secret).

1. `put` then a row then `load` with a new `SecretStore` (restart): the value comes back. With another record id: `Unreadable`. A fixture sealed by TS (take it from `secret_seal.rs` tests) opens. (S1, S2)
2. `infisical:v1:x` without a remote store: `Unavailable`, not `Unreadable`. (S3)
3. Dropping a sealed value: the row is gone and `jobs` has no row. (S7)
4. Dropping a remote reference: one job in the same transaction; a rollback leaves neither. After `finish` the remote delete ran once and the job is gone. (S7-S9)
5. The remote delete fails: the job is due now, with the same key; the handler then deletes and the second run of the same job does nothing. (S9, S13)
6. For each of the ten kinds: one row that holds the reference → no delete; the row changed → delete. `store_write` with the reference in each of the eleven columns → no delete. (S10, S11)
6a. `is_held` for a `secrets` row of the kind `run-secret:x` whose owner has a vault entry that is not `allow`: held, from the worker's pool. (S10)
7. Two `secrets` rows share a reference, one is removed: kind `secret_tables` keeps the remote entry and the job. (S10)
8. Write ahead: the job exists during the remote write; the saving transaction removes it; a save that fails leaves it and `clean_up_unsaved` deletes the entry. (S14, S15)
9. Two saves at once replace the same connection: the loser's new entry is cleaned up, the winner's stays. (order 1, 3)
10. Two connections with one `secretId`: deleting one keeps the `secrets` row; deleting the second removes it. (S16)
11. A payload with kind `x` or without `ref`: dropped, no error, no delete. (S13)
12. No log line of tests 1 to 11 contains a plaintext, a sealed text or a reference.

## Traps

- The sealed text *is* the reference in local mode. Treat a reference as a secret everywhere: not in logs, not in errors, not in a job unless it is remote.
- `seal_secret` uses scrypt and takes tens of milliseconds. Never call it inside a transaction or on the async thread.
- The worker's lease on a job is shorter than 20 attempts × 10 s; one attempt per claim.
- `is_held` compares with the exact text. A row that was re-sealed has another text and does not count as held, which is right.

## Open points

- TS tells other processes about changed secrets on the channel `secret-store-change`; listeners reload messaging, integrations and webhooks. No Rust part listens yet, so nothing is published here. If TS and Rust servers run at the same time, TS caches of changed values live until their own limits. Areas that add a Rust cache must say so.
- TS also cleans remote entries when a user, Space, bot or organization is deleted (`secret-persistence.ts:291-348`). The rows go by foreign key; with local sealing the value is gone with its row. For a remote store the deleting packages must queue the cleanup before they delete the parent (MOD-18 R12); MOD-18 lists the places.
