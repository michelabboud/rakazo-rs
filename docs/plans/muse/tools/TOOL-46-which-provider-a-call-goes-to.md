# TOOL-46 · Which computer provider a call goes to

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-44, TOOL-20, MOD-3 (saved secrets and their change signal), ORG-1 |
| Grade | C: decides whose account is used. Cases marked † exist before the run; deep review. |
| Size | no procedure · about 1,200 new lines without tests |
| Files you may create or edit | new: `crates/computers/src/{router,router_settings,host_aware,services}.rs`, `bins/worker/tests/pg_provider_router.rs`; `bins/worker/src/main.rs` and the place where `bins/api` builds its provider (only to build the router) |
| Shared lines | `crates/computers/src/lib.rs`: module lines |

## Scope

One provider object for the whole program that sends each call to the right connection: the server's own, the one an administrator saved, or the one of a person's or team's account. Also the choice "this Mac" of a local installation, and `ProviderServices` with the database (TOOL-44). Writing the settings is TOOL-33.

## Today in Rust

Both programs make one provider from the environment at start. `crates/contracts` knows `computerHost`; nothing routes by it.

## Contract

```rust
pub async fn create_run_sandbox(pool, secrets, env: &SandboxEnv) -> Arc<dyn SandboxProvider>;
pub async fn load_selection(db) -> Result<Option<SavedSettings>, _>;                 // for TOOL-33
pub async fn load_account_settings(db, home_key: &str) -> Result<Option<SavedSettings>, _>;
pub async fn created_on_own_connection(db, computer: &ComputerRef) -> Result<bool, _>;
```

## Tables

`deployment_settings`, the table of account settings that `loadAccountComputerSettings` reads, `computers`, `computer_teachings` or the table `draftRecordingsOfLease` writes (open it), job queue.

## Behaviour

`G` = `packages/adapters/src/computers/sandbox/configured-sandbox.ts`, `A` = `host-aware-sandbox.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T46-1 | Stored settings are a provider name, the values of its fields (secret ones as ciphertext) and, for a sign-in, a grant. A text that does not parse is "unreadable", not "absent". | G:52-104 |
| T46-2 | The deployment's choice is read from the row of the deployment; a person's from the row of their account, a team's only for computers with scope `team`. Which row belongs to a home key: as cited. | G:134-192 |
| T46-3 | A computer remembers whether its machine was made with the account's own connection; the answer comes from the row, not from the settings of now. | G:194-212 |
| T46-4 | **Order for one call**: kind is not one that can be configured → the server's provider. Own connection of the account, if this machine was made with it → that one. The deployment's saved connection, also an earlier one that is still listed under `connections` and owns the machine → that one. The server's provider, if the kind is its kind. Settings unreadable → an error, never another connection. Nothing found → read fresh once. Then `The computer's provider connection is no longer configured`. | G:345-408 |
| T46-5 | A new machine: the account's own connection first, then the deployment's choice, then the server's. The result says which one it was. | G:434-460 |
| T46-6 | Saved settings are read again after 5 s. A built provider is kept (at most 1,000, oldest out) under the ciphertext and a digest of the values; a change of the secret drops it at once. | G:35, 218-343 |
| T46-7 | The page tools exist when the server's provider has them; for a connection without them the cited refusal is the answer. | G:267-277 |
| T46-8 | All other methods go to the provider of T46-4 unchanged, streams included. | G:462-669 |
| T46-9 | **Services**: `reference_in_use` counts other computers with this kind and machine in `booting`, `running`, `suspending`. `on_unsafe_stop` sets every computer of this machine to `quarantined`, no screen address, screen and control generation + 1, control released; a recording made under that control becomes a draft; no row changed → `Computer recovery requirement could not be recorded`. `abandoned` writes TOOL-31's job. | A:98-145 |
| T46-10 | With a remote disk store the server's provider is wrapped by TOOL-42. Only a kind that offers the host computer gets the host choice. | A:146-157 |
| T46-11 | Host choice: kind `desktop` goes to the host connection (TOOL-59). It is on only when the deployment row says `this-mac`; off → commands on a host computer are refused with `Local computer access is disabled` and `is_running` is false; stop, delete and files still go to the host by the kind of the row. A new machine is made on the side that is switched on; an own reference is only passed on when its kind is the one of that side. | A:159-369 |
| T46-12 | Start never waits for the secret store: a failed first read is a log line `computer_provider.load_failed`, the next call reads again. | A:79-85 |

## Access

The router never takes the connection of another account for a machine: T46-4 ends with an error instead. Keys are decrypted only when a provider is built.

## Transactions and order

Short reads without a transaction. No call to a provider while a database connection is held.

## Build steps

1. Pure routing function over plain data (settings, row facts, kinds) with a table test. 2. Reads. 3. Cache. 4. Forwarding. 5. Services. 6. Host choice. 7. Use it in both programs; without saved settings the behaviour is the one of today.

## Acceptance tests

Port `configured-sandbox.test.ts`, `host-aware-sandbox.test.ts`, `sandbox-safety-stop.test.ts`. Named: 1. † machine made with the account's connection after the account has saved another key; 2. † settings unreadable: error, the server's key is not used; 3. † home key of a team computer reads the team's settings, not the creator's; 4. † unsafe stop while a person has control; 5. secret changed: next call uses the new one; 6. unknown provider name in the row; 7. host switched off during a command.

## Traps

- "Kind" in the row and "kind of the server" differ after an administrator changed the provider. Old machines keep their old connection.

## Open points

None.
