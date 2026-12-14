# ORG-16 · The vault: saved logins, cards, contacts and command variables

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 (`system_tx`, `vault_scope`, vault audit rule), MOD-3 (secret store), ACC-5 (`settings_scope.rs`; path dependency `rakazo-contracts` of `crates/db`), ACC-1 (sends the events after a call). Run it **early**: ORG-17, 19, 24 to 27, 29, the account export and TOOL-19 build on it. This package alone creates `crates/db/src/vault/`; every other area only calls it |
| Grade | **C** (every saved credential). Before the run Ari or Opus writes `bins/api/tests/pg_vault_acceptance.rs` and `crates/db/tests/pg_vault_items.rs` with the cases below. Deep review after the run |
| Size | 4 procedures, the library for ORG-17, 19, 24 to 27; about 1,450 new lines without tests |
| Files you may create or edit | create `crates/db/src/vault/{mod,access,destination,values,items,save,bots}.rs`, `bins/api/src/rpc_vault_pg.rs`, `bins/api/src/rpc_vault_pg/items.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod vault;` · `bins/api/src/lib.rs`: `mod rpc_vault_pg;` · `bins/api/src/app.rs`: the mount, as the guide describes · `bins/api/src/pg_procedures.rs`: the four procedures |

**A** = `vault-access.ts`, **S** = `vault-save.ts`, **I** = `vault-items.ts`, **V** = `vault-values.ts`, **P** = `vault-spaces.ts`, all in `packages/adapters/src/secrets/vault/`; **D** = `packages/adapters/src/secrets/bot-secret-destination.ts`; **R** = `apps/api/src/routes/bots.ts`; **C** = `packages/contracts/src/bots/bot-secrets.ts`.

## Scope

`/rpc/vault/list`, `bots`, `put`, `remove`, and the module every other vault package calls: which vault applies, sealing, opening, saving, listing, choosing bots.

Not in it: `vault/reveal`, `import`, `activity`, `botSecrets/*`, `agentSecrets/*` (ORG-17); the provider refresh that TS runs before `vault/list` (ORG-29 adds it); values in runs (ORG-19, 24, 27); moving stored values to a new key (operator command `content-encryption`, not planned here).

## Today in Rust

- Memory only: `bins/api/src/rpc_vault2.rs`. Its pure functions may be read, not copied blindly: they differ from TS in I3, I4, I5 and I7.
- Complete and to be reused: `crates/contracts/src/bots_secrets.rs` (names, kinds, encode and decode of logins, cards, contacts, `command_variable_name`, `command_variable_problem`, `card_summary`, `card_title`, fixed answers, input and answer types).
- `crates/auth/src/content_crypto.rs`: `seal_text`, `open_text`, `ciphertext_key_id`, `is_ciphertext`. `crates/db/src/space_keys.rs`: `load_space_keys`. **Never** call `ensure_current_key` with a vault scope: it creates a key (K1).
- MOD-3: `SecretStore::{put, load, is_remote}`, `cleanup::{record_in, saved_in, clean_up_unsaved, finish}`.
- ACC-5: `settings_target`, `lock_space_settings`.

## Tables

- `vault_credentials`: `id` (24 hex), `userId`, `spaceId` null = the account's vault, `name`, `title`, `note`, `origin` (`''` for kinds without a site), `auth` jsonb (`{"type":…}`), `ciphertext`, `policy` (`allow`, `ask`, `off`), `alsoOn` text[], `codesStoppedAt`, `createdAt`, `updatedAt`. Unique on (`userId`,`spaceId`,`name`), where two nulls in `spaceId` count as equal (`vault_credentials_userId_spaceId_name_key`).
- `vault_credential_limits`: `credentialId`, `userId`, `spaceId`; unique (`credentialId`,`spaceId`). A row = in this space the item is limited to chosen bots.
- `vault_credential_bots`: `credentialId`, `botId`, `userId`, `spaceId`; unique (`credentialId`,`botId`).
- Both go with the credential, with the space and (choices) with the bot by foreign key.

## Behaviour: which vault

| Id | Rule | TS |
|---|---|---|
| W1 | A call acts for one person in one space. Vault rows are `userId` = person and `spaceId` = the space when the target is `space`, else `spaceId IS NULL`. The target is the given `scope`, else `settings_target(…, Credentials)`. | A:111-115 |
| W2 | A **write** with `scope: "space"` while the person has no own credentials in that space: 400 "This Space uses the account vault". Reads with `scope: "space"` answer what is there (nothing). | A:49, 104-109 |
| W3 | For a bot (`bot_id` set, ORG-19 and later) only items count whose `policy` is not `off` and which are either not limited in this space or chosen for this bot. A limit in another space never applies. Without `bot_id` every item counts. | A:119-139 |
| W4 | `hidden_from_bot(name)`: the name is taken in the vault but W3 does not show it. Text for a bot: "That name can't be used. Use another name."; for the person answering for the bot: `BLOCKED_ITEM_ANSWER` when the policy is `off`, else `UNCHOSEN_ITEM_ANSWER`. | A:142, 244-259 |

## Behaviour: values

| Id | Rule | TS |
|---|---|---|
| K1 | Key scope: `vault:<spaceId>` for a space's vault, `user:<userId>` for the account's. Associated data: table `vault_credentials`, column `ciphertext`, row id, owner = `userId`. | V:17-27 |
| K2 | Sealing: the content key ring is configured **and** writes sealed text **and** the secret store is the local one **and** a key row of this scope exists → `seal_text` with the newest version. In every other case `SecretStore::put` with the item's id as record id. A key is never created here. | V:59-72 |
| K3 | Opening: text with the content prefix `rkz1:` → the key it names; every other text → `SecretStore::load` with the item's id. | V:75-84 |
| K4 | Named key missing, key of another scope, or damaged text: unreadable for good. Key manager or remote store does not answer: temporary. The two are separate error values; callers decide by them. | V:87-119 |
| K5 | Ring not configured and the text needs it: "Vault item encryption is unavailable" as an internal error (500 to the client, class only in the log). | V:29-33 |

## Behaviour: destination

| Id | Rule | TS |
|---|---|---|
| D1 | `normalize_destination(name, origin, auth)`: rules of the contract; every failed rule is reported together: 400 `Invalid credential destination — <path>: <message>; <path>: <message>`, path `credential` when empty. Kinds with a site keep only the origin of the URL. Kinds `command`, `card`, `contact` have origin `''`. | D:64-79 |
| D2 | Plain HTTP on a private host is allowed only with `RAKAZO_SECRETS_ALLOW_PRIVATE_HTTP=1`. Read it once when the server starts. | D:60-62 |
| D3 | `put`: an origin of at most 2,048 characters that is an http or https URL without user name and password is cut to its origin first; anything else is passed on unchanged, so that D1 refuses it. | R:134-137; D:270-284 |
| D4 | Canonical values. Login: decode, encode as `{fields, otp?}`; failure 400 "A website login needs a label and a value for every field", or, when only `otp` is wrong, `AUTHENTICATOR_KEY_UNREADABLE`. Card: JSON of a card, else "Invalid card". Contact: else "Invalid contact". `command`: no NUL, no unpaired surrogate, else "Credential cannot be used with this authentication method". Bearer, header, basic: the header made from it must be a valid HTTP header value that is kept unchanged, else the same text. No message contains the value. | D:33-57, 341-387; S:111-125 |

## Behaviour: saving

| Id | Rule | TS |
|---|---|---|
| P1 | Value length 1 to 16,384 (UTF-16 units), else 400 "Invalid credential length". | S:104-105 |
| P2 | `policy` is not accepted for a contact, and `ask` only for a login: 400 "This item can't be used that way". | A:283-291 |
| P3 | `alsoOn` only for a login (an empty list is fine for all): the text of P2. Each entry trimmed and cut to its HTTPS origin; one that is none: 400 "Invalid credential destination — every other site must be an HTTPS address a login can be saved for". Stored once each, without the item's own origin. A bot may never send it: the text of P2. | A:294-306; S:109 |
| P4 | An existing name keeps its destination. Another kind, another site or other auth details: 400 "Remove the existing credential before changing its destination". Exception for ORG-19: `replaces` = the id of the saved login, both are logins, the new site is HTTPS and nothing else differs. | S:146-160; D:314-335 |
| P5 | `create_only`: the name is taken → error `AlreadySaved` ("A credential with this name is already saved"). `unchanged {id, ciphertext}`: the row is not exactly that one → the same error. | S:147-151 |
| P6 | At most 1,000 items in one vault; the next new one: 400 "Credential limit reached". | S:161 |
| P7 | A login saved without `otp` in the **given** JSON keeps the saved key; `otp` present and empty removes it. If the saved value cannot be read for now: 409 "The saved login could not be read. Try again."; if it is unreadable for good, there is no key to keep. | S:138-143, 177-180, 260-297 |
| P8 | A save started by a bot (`bot_id` set) that moves the login to another site drops the key and `alsoOn`. | S:132-145, 235-236 |
| P9 | Saving over a login that belongs to a connected password manager is refused unless the provider route does it: call `provider_overwrite_allowed(&row, &opened)`; here it always allows, ORG-29 fills it. | S:171-176 |
| P10 | `command`: another item, saved in the vault that applies, exports the same variable name: 400 `Invalid credential destination — name: <other name> is already exported as $<VARIABLE>`. Two names can give one variable (`a-b`, `a_b`). For a bot, a name hidden from it (W4) reads `another saved item`. | S:213-218; `vault-commands.ts:158-178` |
| P11 | Update writes `origin`, `ciphertext`, `updatedAt` and only the labels that were given. The owner's save clears `codesStoppedAt`; a bot's save does not. Without `alsoOn` in the call, a login that moved to one of its other sites loses that entry. | S:226-250 |
| P12 | A new row: id of 12 random bytes as hex, `policy` `allow` when not given. | S:181, 251-255 |
| P13 | `new_login_only` (import, ORG-17): the item counts as saved when a readable login on this origin, or with it in `alsoOn`, has the same user name; compare as `vaultLoginKey` (`packages/contracts/src/integrations/vault-import.ts`). The user name is the first field that is not hidden. Unreadable for now: the error of P7. Result: "A login for this site and username is already saved". | S:299-337; A:277 |

## Behaviour: choosing bots

| Id | Rule | TS |
|---|---|---|
| B1 | `allBots: true`: delete the limit and the choice of this person and space. `allBots: false` alone: create the limit; if it is new, delete old choices. `botIds`: create the limit and make the choice exactly this set. Neither given: nothing. | A:157-199 |
| B2 | Every id must be a bot of this space, and the space must use the vault the item is in; else 400 "Choose from your bots in this Space". Archived bots count. | A:186-191 |
| B3 | `everySpace` with the account's vault: one choice for every space of the person that uses the account's vault (membership exists, space not being deleted, no own credentials there). An id outside those spaces: the text of B2. A space that is not limited yet and whose active bots are all in the choice stays unlimited. Every other space gets B1 with its part of the ids, also when that part is empty. Other people's rows are never touched. | A:205-241; P:18-46 |
| B4 | Reading. One space: `allBots` = no limit row; then `botIds` is empty even if rows exist. Every space: no limit anywhere → `allBots` true; else the chosen bots of limited spaces and all active bots of the others, spaces in order of `space_members.createdAt`. | I:269-293; P:53-87 |

## Behaviour: the procedures

| Id | Rule | TS |
|---|---|---|
| I1 | `list`: optional `{scope, everySpace}`. Items ordered by `name`. | R:840-852; I:228-266 |
| I2 | Preview: a login gives its first visible field as `username` and `otp: true` when it has a key; a card its summary; a contact the contact. Nothing for the other kinds or an unreadable value (one warning with the item id). At most 8 values are opened at once. | I:174-193; A:275 |
| I3 | Title: the saved one; else the card's title; else the contact's name; else the site's host **with port**, without a leading `www.`; else the name. | I:196-205 |
| I4 | `auth` is null when the stored kind or destination no longer passes D1; the item is still listed and can be removed. An unknown `policy` reads as `allow`. | R:259-273 |
| I5 | Answer fields: `name`, `origin`, `auth`, `title`, `note`, `preview` (absent when none), `policy`, `allBots`, `botIds`, `alsoOn` (only for a login), `createdAt`, `updatedAt` with milliseconds. Never the id, never the value. | R:274-290 |
| I6 | `put` without value: without a name 400 "A new item needs its value"; unknown name 404 "Credential not found"; else only title, note, policy, bots, `alsoOn` change. `codesStoppedAt` stays. | R:117-131; I:329-366 |
| I7 | `put` without a name makes a new item. Base of the name: the given title, else the card's, contact's or site's title of the value. Name: NFKD, lower case, every run of characters outside `a-z0-9` becomes one dash, then leading characters that are not letters and one trailing dash go, then at most 56 characters; nothing left → the kind (`login`, `card`, …). Taken → `-2`, `-3`, … If another save takes the name first: again, three attempts in all. | R:165-181; I:208-225, 299-326 |
| I8 | Answer of `put`: the item as in `list` for the same scope. Not found: 409 "Credential was not saved". | R:251-258 |
| I9 | `remove` `{name, scope?}`: `{ok: true, removed}`; an unknown name gives `removed: false`. Works for unreadable items. | R:905-912; I:397-407 |
| I10 | `bots`: every bot of the spaces of B3: `id`, `name`, `color`, `avatarSet` (absent when unknown), `spaceId`, `archived`, `spaceName`; in a space pinned first, then `position`, then `createdAt`. | R:853-865 |

## Access

Every signed-in member, for their own vault only. No role, also no owner role, opens another person's items. B3, B4 and I10 read across spaces: use ORG-1's `system_tx` with the person's id in every condition. ACC-1 sends the `vault` signal and the security events of `put` and `remove`; do not send them here.

## Transactions and order

`store(…)`, at most three attempts over the whole of it when the result is a serialization failure, a deadlock or one of the two "changed" conflicts below:

1. Without a transaction: P1 to P3, D1, D4, W2, read the existing row, W4, P13, P4 to P6, P7, seal (a remote store is called here).
2. Transaction, read committed: `lock_space_settings` → `SELECT … FROM "user" WHERE id = $1 FOR UPDATE` → the credential row `FOR UPDATE` → W2 → W4 → the vault rows of W1 changed: 409 "Vault changed while saving; retry" → P13 → P4 to P6 → P10 → the row is another one than in step 1, or P7 was used and the sealed text changed, or it names another key: 409 "Credential changed while saving; retry" → write → B1 to B3 → MOD-3 `record_in` for a replaced remote reference and `saved_in` for the new one → commit.
3. After the commit `finish`; after a failure `clean_up_unsaved`.

`remove` and I6: the same two locks, then the row. All vault writes of one person wait for each other on the `user` row; the count of P6 rests on that. A violation of the unique index (TS writes at the same time) is `AlreadySaved` for a new item (I7 takes the next name), else `Retry`.

## Build steps

1. `access.rs`: `VaultScope { user_id, space_id, vault: Option<SettingsScope>, bot_id: Option<String>, every_space: bool }`, `lock_vault`, `vault_space(conn, &scope) -> Option<String>`, `usable_filter`, `hidden_from_bot`, `VaultError` with `Refused(String)`, `Full`, `LoginAlreadySaved`, `SpaceVaultNotInUse`, `AlreadySaved`, `Retry(String)`, `Unavailable`, `Db`.
2. `destination.rs` (pure): D1 to D4, `same_destination`, `can_replace_site`, `credential_header`.
3. `values.rs`: `VaultValues { store: SecretStore, ring: Option<…> }` with `seal`, `open -> Result<SecretText, OpenError>`.
4. `save.rs`: `SaveInput`, `prepare`, `Prepared::store_in(tx)`, `store`. Two prepared items must be storable in one transaction (ORG-27 needs it).
5. `bots.rs`, `items.rs` (`list`, `relabel`, `remove`, `free_name`, `item_id`).
6. Handlers, mount, allow list. ORG-17 adds its procedures to the same handler module folder.

## Acceptance tests

1. Save a login, a card, a contact, a command variable, a bearer key; `restart()`; `list` shows all with preview and title; the table holds no plain value. (K2, K3, I2, I3, I5)
2. An item written by TS with the secret store and one with a vault key open; the fixture of the second needs a key row with scope `user:<id>`. Without a key row the new value is written by the store. (K1 to K3)
3. Space with own credentials: two separate lists; `scope` picks; writing to the space's vault without own credentials is refused. (W1, W2)
4. Change title only; change value without `otp` keeps the key; with empty `otp` removes it; with an unreadable saved value (wrong key) saves, with an unavailable store gives 409 and changes nothing. (I6, P7)
5. Another site under the same name refused; `a-b` and `a_b` as command variables refused. (P4, P10)
6. The 1,001st item refused, a replacement at 1,000 allowed. (P6)
7. Names: `Home` twice, `Überweisung 24`, `2 Wege`, an emoji title, a title of 100 letters. (I7)
8. Two creates of one title at the same time, 20 rounds: two items with different names; two saves of one name: one row. (I7, locks)
9. Bots: the whole of B1 to B4 with two spaces, one of them with own credentials, one bot archived; a bot of another space refused and nothing changed.
10. Another member, an organization owner and an outsider see and change nothing of a person's vault, in both scopes. (Access)
11. Remove: limits and choices are gone; `removed: false` for an unknown name. (I9)
12. Own credentials switched off while a save waits for the lock: 400 or 409, and no row remains. (W2, step 2)
13. A refused value appears in no message, log line or event. (D4)

## Traps

- `seal` takes the **item's** id and vault. Moving a row to another space or person without sealing it again makes it unreadable.
- Compare stored kinds after parsing, not the JSON text: `jsonb` does not keep the order of keys. TS compares the parsed form in the order of the contract.
- `updatedAt` has no default. `ON CONFLICT ("userId","spaceId",name)` finds a row with `spaceId` null too.
- Length limits count UTF-16 units, as everywhere in TS.
- `SecretText` and `SaveInput` get a `Debug` without the value.

## Open points

None.
