# ORG-29 · Password managers: the list of items and the logins made from it

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-25, ORG-16, MTG-1 (`with_lease`), ORG-1 (`vault_scope`, vault audit rule) |
| Used by | ORG-26 (refresh before `list_secrets`; `find_provider_login`) |
| Grade | **C** (writes saved logins without a person at the screen). Before the run Ari or Opus writes `bins/api/tests/pg_provider_logins.rs` with the cases below and a fake server that speaks the protocol. Deep review after the run |
| Size | 3 procedures, 1 library; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/vault/providers/{catalog,mirror,logins}.rs`, `bins/api/src/rpc_providers_pg/logins.rs`; edit `bins/api/src/rpc_providers_pg.rs` (three handlers, refresh in `status`), `bins/api/src/rpc_vault_pg/items.rs` (refresh in `list`), `crates/db/src/vault/save.rs` (only `provider_overwrite_allowed`, and the two options of V1) |
| Shared lines | `crates/db/src/vault/providers/mod.rs`: module lines · `bins/api/src/pg_procedures.rs`: `credentialProviders/sync`, `logins`, `saveLogin` |

**Y** = `provider-logins-sync.ts`, **U** = `external-login-use.ts`, **E** = `external-login-value.ts`, all in `packages/adapters/src/credential-providers/`; **R** = `apps/api/src/routes/credential-providers.ts`; **B** = `apps/api/src/routes/bots.ts`; **S** = `packages/adapters/src/secrets/vault/vault-save.ts`.

## Scope

Reading what a paired server offers; keeping one login in the vault for every item; `/rpc/credentialProviders/sync`, `logins`, `saveLogin`; the refresh before a vault is listed; the rule that typed logins and provider logins never replace each other.

Not in it: filling, codes, saving a new login at the server (ORG-26); a timer (there is none: only reads refresh).

## Today in Rust

ORG-25 gives the client, the rows and `origins_for`. ORG-16 gives `save::{prepare, store}`, `free_name`, `lock_vault`, and the hook `provider_overwrite_allowed`, which allows everything. Memory handlers: `bins/api/src/rpc_registry_fill.rs`.

## Tables

`vault_credentials` (a provider login is kind `login` whose opened value is `{"external":{…}}`), `secrets` (ORG-25), `leases`.

## Behaviour: reading the list (`catalog.rs`)

| Id | Rule | TS |
|---|---|---|
| L1 | One read per connection at a time. In one process a second caller joins the running read. Between processes: lease `credential-provider-catalog:<user>:<connection>`, 30 s, 10 tries 300 ms apart when it is held. | Y:64-68, 90-124 |
| L2 | With the lease: a stored list whose `syncedAt` is not older than the start of this call is the answer, without asking. No usable key: `NotAllowed`. | Y:126-137 |
| L3 | `GET /v1/catalog`, value kind `catalog`, item and origin empty. Value: `{items: at most 500, saves?: true}`; an item that breaks the contract is left out, the others count. | Y:139-145; U:390-415 |
| L4 | Success: list with `syncedAt` = `triedAt` = now, `saves` only when true; signal `vault` to this person's scope. | Y:156-158; `credential-provider-store.ts:253-271` |
| L5 | Failure: the old items and `syncedAt` stay, `triedAt` = now; then the error of ORG-25 Q7. | Y:146-155; store 274-293 |
| L6 | Both writes check the lease in their transaction. | Y:150, 156 |
| L7 | One warning per failed read: connection id and the reason class (`busy` when the lease was not free). | Y:107-120 |

## Behaviour: refresh and mirror (`mirror.rs`)

| Id | Rule | TS |
|---|---|---|
| M1 | `refresh(user, space, vault?)`: no allowed origin → nothing. For every connection that has a key and an allowed origin, side by side: read again when no list is stored or `triedAt` is 10 minutes old or more. Wait at most 3 s. Failed: the stored list is used. Late: the read goes on, and when it is done the mirror runs; its failure is logged. Then M2. | Y:160-201 |
| M2 | The vault (ORG-16 W1) is chosen once and used for lease, mark and logins. | Y:269-276 |
| M3 | Mark: JSON text of the list `[connection id, syncedAt or null]` of **all** connections of the person, sorted; null for one that is not mirrored now (no key, not allowed) or was never read. Stored mark equal, or no mark and no connection: done, no login is opened. | Y:231-249, 277-282 |
| M4 | Else lease `credential-provider-mirror:<user>:<space or "account">`, 30 s, 10 tries; read connections and lists again; mark equal now → done; mirror; store the mark with the lease. Signal `vault` if anything changed. | Y:283-301 |
| M5 | For each provider login of the vault: its connection exists but is not mirrored now → leave it. `auto` and (item gone, or connection gone, or the login's site is not one of the item's HTTPS sites) → delete it. Not `auto` and item gone → leave it. Else `fields` and `code` follow the item; if that changes something, save over exactly the row that was read. | Y:348-374 |
| M6 | For each item of a list without a login that points at it, with at least one HTTPS site: new login at the first site, title = the item's trimmed title cut to 120 UTF-16 units, or the host without `www.`; free name (ORG-16 I7) with kind `login`; reference with `auto: true`; only if the name is still free. | Y:375-392 |
| M7 | A refused save (vault full, name taken, row changed) skips that login with one warning; every other error stops the mirror without a mark. A login that cannot be opened stops the mirror too: its item would be added twice. | Y:436-467, 494-509 |
| M8 | Every change: event `credential.created`, `.changed` or `.deleted` with `{procedure: "credentialProviders.mirror", kind: "credential_provider_login", connectionId, name}`. | Y:330-347 |
| M9 | Every write of the mirror checks the lease in its own transaction. | Y:399-413, 439-460 |
| M10 | `refresh` before `vault/list` (vault = the given `scope`), `credentialProviders/status` and `logins`: an error is logged and the list is answered all the same. | B:840-852; R:76-78, 130, 236 |

## Behaviour: the vault's save

| Id | Rule | TS |
|---|---|---|
| V1 | `SaveInput` gets `provider: bool` and `lease: Option<(&str, i64)>`. With `provider` the value must be a valid reference and is stored as `{"external":…}`, else 400 "Invalid login"; ORG-16 P7 and P8 do not apply. With `lease` it is checked first in the transaction. | S:100-146, 339-347; E:119-127 |
| V2 | `provider_overwrite_allowed`: existing row is a provider login and the save is not from a provider route: 400 "This login fills from a credential provider. Change it in its settings." The save is from a provider route and the row is none: 400 "A credential with this name already exists." A value that is unreadable for good counts as none. | E:129-151; S:171-176 |

## Behaviour: procedures

| Id | Rule | TS |
|---|---|---|
| R1 | `sync`: O2 empty → 404 as `connect`; own connection else 404; no key or origin not allowed: 400 "Pair this provider first."; L1 (its error is the answer: 503 `PROVIDER_UNREACHABLE`); mirror the vault that applies; answer the connection. | R:201-211 |
| R2 | `logins` `{scope?}`: no allowed origin → `[]`. M10. Every login item of the vault in order of `name` whose value is a valid reference. | R:232-248 |
| R3 | A login in answers: `name`, `title`, `note`, `site` (= `origin`), `connectionId`, `itemId`, `fields`, `updatedAt`. | R:110-124 |
| R4 | `saveLogin` with `name`: no provider login of this name: 404 "Provider login not found". Title or note differs from the saved one: `auto` goes. `code` follows the stored list if the item is in it. Everything else of the reference stays, also the site. | R:253-278 |
| R5 | Without `name`: `connectionId`, `itemId` and `site` needed: 400 "Pick a provider item and its site."; own connection else 404; origin not allowed: 400 "This provider isn't available here."; item unknown, or `site` is not an HTTPS origin of it: 400 "Pick one of the item's HTTPS sites.". Reference without `auto`. | R:64-71, 279-299 |
| R6 | Title: given, else the saved one, else the host of the site without `www.`. Note: as given. | R:300-316 |
| R7 | An existing login is saved only over the row that was read; changed meanwhile: 409 "The login was not saved.". A new one gets a free name and is saved only if it is still free. Answer: the login read again; gone: the same 409. | R:317-332 |

`saveLogin` and `sync` write no event besides M8, as in TS (the only events of these routes are at R:156, 181 and 220).

## Access

As ORG-25. `scope` picks the vault as in ORG-16 W1 and W2.

## Transactions and order

Lease → network → write with lease check. Never a vault lock while the server is asked. In one mirror each login is a transaction of its own; a stopped mirror leaves the old mark, so the next read does the rest.

## Build steps

1. V1, V2. 2. `catalog.rs`, with a process-wide map of running reads keyed by user and connection. 3. `mirror.rs`: pure `plan(connections, lists, logins) -> Vec<Change>` for M5 and M6, then the writes. 4. `logins.rs`: `find_provider_login(scope, name)` (ORG-26 uses it), `save_login`. 5. Handlers; the refresh calls of M10.

The late part of M1 runs as a task of the server that is awaited at shutdown.

## Acceptance tests

1. Pair, sync: three items → three logins with the right names, sites, fields; `restart()`; `vault/list` shows them. (L3, L4, M6)
2. An item with two labels that differ only in case is left out, the rest is there. (L3)
3. Second read within 10 minutes: the fake server saw one request. After 10 minutes (stored time moved by SQL): two. (M1)
4. Server off: `vault/list` answers in time, `triedAt` moved, items stay. Server that answers after 4 s: the list is answered after 3 s and the new login is there later. (L5, M1)
5. Ten reads at once, and five in each of two processes: one request. (L1, L2)
6. Item removed, item with a new field, item whose first site changed: M5, for `auto` and for a renamed login.
7. Two mirrors of one vault at once, 20 rounds: one login per item. (M4)
8. The lease is lost between two writes: nothing more is written. (M9)
9. A vault in step: no login is opened (count the calls of the store). (M3)
10. Origin removed from the setting: logins stay; connection removed: `auto` logins go. (M5)
11. Two vaults, account and space: each has its own mark. (M2, M3)
12. `vault/put` over a provider login and `saveLogin` over a typed one refused. (V2)
13. `saveLogin`: every text of R4 to R7; a sync between read and save gives 409.
14. Vault with 999 items and three new ones: one is added, the others skipped, no error. (M7)
15. A login that cannot be opened: no login added, no mark; `logins` skips it. (M7, R2)
16. Another member sees and changes nothing.

## Traps

- M3 needs the same text as TS: `JSON.stringify` of the sorted list. Sorting compares each entry as text `id,syncedAt`.
- In M5 "connection exists" means stored at all, not usable.
- The process map must drop its entry also when the read fails or is cancelled.
- `saves` is kept when a later read fails.

## Open points

None.
