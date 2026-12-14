# MEM-7 · Memory settings: connect, change and disconnect a memory service

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1, MEM-3 (`bins/api/src/rpc_memory_pg.rs`), MEM-4. MEM-5 and MEM-6 add their services by themselves; without them a connect answers "is not available". |
| Grade | **C**: stored keys, roles. Tests 1-12 must exist before the run; deep review after it. |
| Size | 6 procedures; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/memory_settings.rs`, `bins/api/src/rpc_memory_settings_pg.rs`, `bins/api/tests/pg_memory_settings_acceptance.rs`; edit `bins/api/src/rpc_memory_pg.rs` (dispatch of the six names), `bins/api/src/app.rs` (remove the old memory router from the PostgreSQL mount) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod memory_settings;` · `bins/api/src/lib.rs`: `mod rpc_memory_settings_pg;` · `bins/api/src/pg_procedures.rs`: the six names |

## Scope

`memory/providers`, `providerConfig`, `connectProvider`, `updateProvider`, `setDefaultScope`, `disconnectProvider`. After this package every `memory/*` procedure is on PostgreSQL.

## Today in Rust

`bins/api/src/rpc_memory2.rs` 1198-1570 answers them from memory and checks nothing over the network. Reuse `provider_descriptors` (1258), `convert_field` (1272), `serialize_conn` (1234) and the two texts; `connection_version` (1202) only if it equals P4. Sealing: `rakazo_auth::secret_seal::{seal_secret, open_secret}`. Reading the stored connections and the form check: MEM-4.

## Tables

`space_memory_configs` and `secrets` as in MEM-4. `secrets.id` is created before sealing, because the id is part of the seal.

## Behaviour

P = `/home/michel/projects/rakazo/apps/api/src/integrations/memory-provider-config.ts`.

| Id | Rule | TS |
|---|---|---|
| P1 | `providers`: the five descriptors in the order of `MEMORY_PROVIDER_IDS`; no secret and no saved value. | `packages/adapters/src/memory/memory-provider-factory.ts:47-60` |
| P2 | The copy a call acts on: the given `scope`; omitted → `space` when the space has a row, else `account`. | P 47-60 |
| P3 | Writing the `space` copy needs a space owner: 403 "Only the space owner can do that". Reading does not. The `account` copy is always the caller's own. | P 61-64; `packages/db/src/spaces/space-members.ts:32-37` |
| P4 | Answer of every procedure except disconnect: `provider, settings, defaultMemoryScope, updatedAt, connectionVersion, connectionLabel` (label absent for an unknown service); never credentials. `connectionVersion` = SHA-256 hex of `<secret id>:<updatedAt as ISO with milliseconds>`. `updatedAt` of the account copy is the record's `createdAt`. | P 115-121, 558-577 |
| P5 | `providerConfig`: nothing connected → `null`. An account record that opens but is not valid → `null` with a warning. A record that cannot be opened → error. | P 142-160 |
| P6 | `expectedConnection` given and different from P4's version of what is stored, or nothing stored: 409 "The memory provider was changed somewhere else. Reopen Memory to see it." | P 127-140 |
| P7 | Nothing connected on update and set scope: 404 "No memory provider is connected." P6 is checked first. | P 68-72, 206-211, 471-475 |
| P8 | `connectProvider`: unknown provider 400 `Unknown memory provider "<id>".` `expectedEmpty: true` and something is stored in that copy: P6's 409, checked before and again inside the save. An invalid account record counts as empty and is replaced, if it is still the same one. | P 162-192, 389-391, 531-533 |
| P9 | `updateProvider`: does what the key reaches change? Compare the credential target of the new and the stored settings. It changes: only the credentials in the request are used. It does not: the non-empty ones of the request over the stored ones, and a stored `baseUrl` keeps its spelling. | P 212-261 |
| P10 | Stored credentials that cannot be opened: with a new key typed, go on with it and log a warning; with nothing typed, an error. | P 224-247 |
| P11 | Settings that no form field holds (`keptSettings`) are carried over. The provider and the default scope stay. | P 253-269 |
| P12 | Order before saving: form check (MEM-4 F2) → classify → private without the operator's setting: 403 "Forbidden" → check with the key → private again: 403. Every other failure of these steps: 400 with its text. | P 310-344 |
| P13 | Saving the space copy on update: the row must still have the secret id and the `updatedAt` that were read, else 404 "Not Found". | P 378-388 |
| P14 | Credentials equal to the stored ones (compared as sorted pairs): the secret row stays and only its `userId` becomes the caller. Otherwise a new secret row, then the old one is deleted. Waiting jobs are bound to the secret id, so this decides whether they go on. | P 353-367, 393-429 |
| P15 | `updatedAt` of the space row is now, but at least one millisecond after the old one. | P 123-125, 419, 494 |
| P16 | The account copy is one sealed record `{provider, settings, credentials, defaultMemoryScope}`. Every change inserts a new record and deletes all older ones of that kind. When the newest is not the one that was read: P6's 409. | P 508-556 |
| P17 | `setDefaultScope` sends nothing over the network. Space copy: scope and `updatedAt` change. Account copy: P16. | P 459-502 |
| P18 | `disconnectProvider`: space copy: the config row and its secret are deleted; nothing connected is success unless P6 applies. Account copy: all records of the kind. Answer `{ok: true}`. | P 579-623 |
| P19 | Signals after each of the four writes: `memory` on `preferences:<user>` always, and on the space unless the request said `scope: "account"`. | `apps/api/src/routes/memory.ts:39-43, 271-295` |

Input: `provider` 1 or more characters; `settings` and `credentials` objects of strings; `defaultMemoryScope` default `isolated` (`packages/contracts/src/bots/bots-rpc.ts:204-267`).

## Access

Signed-in member through `Tenant::begin` in every transaction. P3. Ownership is checked before the network check and again inside the saving transaction.

## Transactions and order

- The network check runs with no open transaction.
- Saving: `Tenant::begin` → owner check → `pg_advisory_xact_lock(hashtextextended('memory-provider:space:' || spaceId, 0))` or `'memory-provider:account:' || userId` → read the row `FOR UPDATE` → compare (P6, P8, P13, P16) → secret → config → delete the old secret → commit → signal. It replaces TS's serializable transaction with retries.
- Deleting a `secrets` row deletes the `space_memory_configs` row that points to it (foreign key). So on a replacement the config must point to the new secret **before** the old one is deleted. Disconnecting the space copy: delete the secret, the config goes with it.

## Build steps

1. `memory_settings.rs`: `read(space|account)`, `save_space`, `save_account`, `set_space_scope`, `disconnect`, errors `Changed`, `NotConnected`, `Gone`, `NotOwner`.
2. `rpc_memory_settings_pg.rs`: P2-P12 in this order; `mod` private, no function returns credentials outside of it. The checker is a trait, `LiveMemoryChecks` in production, a fake in tests.
3. Dispatch, mounts, allow list.

## Acceptance tests

1. Connect a space copy; after `restart()` it is read; the `secrets` row holds no readable key; no answer and no log line holds it.
2. A member who is not an owner: 403 on the four writes of the space copy, before any network call; reading works; the same member connects the account copy.
3. Omitted scope: goes to the account without a space row, to the space with one.
4. `expectedEmpty` with something stored; two connects with it at once: one wins.
5. Stale, right and missing `expectedConnection` on update, scope and disconnect.
6. Update without a key and unchanged target: the fake sees the stored key, the secret id stays, `updatedAt` grows even twice within a millisecond.
7. Update with another base URL and no key: the fake sees no key. The same for another Honcho workspace and another Hindsight bank.
8. A base URL that differs only in a trailing slash: the stored spelling and the key are kept.
9. A disconnect while the network check runs: the update answers 404 and stores nothing; no orphan secret row remains.
10. Damaged account record: config `null`, connect replaces it. Wrong encryption key: config is an error; update with a typed key works on the space copy.
11. Private endpoint with the setting off: 403, the server saw nothing. Failing check: 400 with its text.
12. Account copy: after connect, update and scope change exactly one record is left; another user's record is untouched.
13. Signals for each write with `scope` account, space and omitted.
14. Outsider, former member, foreign space id, signed out.

## Traps

- `seal_secret` needs the new row id. Sealing with the old id makes the record unreadable.
- The answer of P4 must be built from the stored row, not from the request.
- 403 of P12 has the plain text "Forbidden" and no hint; the interface shows its own.

## Open points

- TS also deletes a value from a remote secret store when one is configured. The Rust server has only the sealed form in the row. If another area adds a remote store, P14, P16 and P18 must call its delete.
