# ORG-17 · Vault: showing a value, import, activity, and the older secret procedures

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-16, ORG-1 (vault audit rule, `security_events::record`) |
| Grade | **C** (the only procedure that returns a saved value). Before the run Ari or Opus writes `bins/api/tests/pg_vault_more_acceptance.rs`. Deep review after the run |
| Size | 9 procedures; about 800 new lines without tests |
| Files you may create or edit | create `bins/api/src/rpc_vault_pg/{reveal,import,activity,legacy}.rs`, `crates/db/src/vault/activity.rs`; edit `bins/api/src/rpc_vault_pg.rs` (match arms), `crates/db/src/vault/mod.rs` (`pub mod activity;`), `crates/db/src/vault/items.rs` (one read function) |
| Shared lines | `bins/api/src/pg_procedures.rs`: the nine procedures |

**R** = `apps/api/src/routes/bots.ts`, **G** = `apps/api/src/bots/agent-secrets.ts`, **T** = `packages/adapters/src/secrets/vault/vault-activity.ts`, **M** = `packages/contracts/src/integrations/vault-import.ts`, **I** = `packages/adapters/src/secrets/vault/vault-items.ts`.

## Scope

`/rpc/vault/reveal`, `import`, `activity`; `/rpc/botSecrets/list`, `put`, `remove`; `/rpc/agentSecrets/list`, `put`, `remove`; and `record_item_use`, which every package that uses a value in a run calls.

Not in it: the vault itself (ORG-16), reading an export file (the apps do it), uses by runs (ORG-24, 26, 27).

## Today in Rust

- Memory: `bins/api/src/rpc_vault2.rs` (reveal, import, activity), `bins/api/src/rpc_registry_fill.rs` 269 to 274 (`agentSecrets/*`, `botSecrets/*`).
- Identity confirmation: `AuthStore::has_recent_identity_confirmation`, used as in `rpc_bots2.rs` 811 to 828 (same code, text and status). Reuse it.
- `vault_import_origin` in `rpc_vault2.rs` 465 is incomplete (I2). Write it again in `import.rs`; the URL rules come from the crate `url`, which `bins/api` already has.

## Tables

As ORG-16. `audit_events` is read here. The tables `bot_secrets` and `agent_secrets` belong to older versions: nothing reads or writes them.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| V1 | `reveal` `{name, scope?}`. First the confirmation: without one of this session that is recent enough 403 `IDENTITY_CONFIRMATION_REQUIRED` "Confirm it's you", before the item is looked for. A request with an API key has no session and gets the same 403. | R:869-870 |
| V2 | The vault is resolved once (ORG-16 W1) and the same value is used for reading and for the event. Unknown name: 404 "Credential not found". | R:871-880 |
| V3 | Answer: a login `{fields, otp?}`; a card `{card: {…}}` in full; every other kind `{value}`; a contact is also `{value}` with its JSON text. | I:380-395 |
| V4 | Then the event `credential.revealed` with metadata `procedure` `vault.reveal`, `kind` `vault_credential`, `scope`, `name`. Written before the answer leaves; a failed write is logged and the answer still sent. | R:881-891; ORG-1 A4 |
| V5 | A value that does not open is an internal error: log the item id and which of the two kinds of ORG-16 K4 it is. No event. | I:387 |
| I1 | `import` `{scope?, rows}`: 1 to 100 rows of `title` (at most 80), `origin` (2,048), `username`, `password` (4,096 each), no other fields. Rows are handled one after the other in the given order. | M:14-28 |
| I2 | The site of a row: split at commas and line breaks, trim, take the first part that gives an HTTPS origin. Without `://`, `https://` is put in front. A trailing dot of the host is dropped. A part without scheme needs a dot in its host, and an address of four numbers only counts when all four were written (`3.14` is none). User name or password in the URL: not this part. | M:273-299 |
| I3 | Order of checks per row: no site → `notHttps`; empty password → `noPassword`; the vault was found full earlier in this call → `limit`; then save. | R:213-219 |
| I4 | The login: field `Username` (visible) only when the trimmed user name is not empty, value as given; field `Password` (hidden). The title is saved as given; the item's name comes from the title, else from the site (ORG-16 I7). | M:254-262; R:220-235 |
| I5 | Saved with ORG-16 P13. Already there → `duplicate`; full → `limit` and all later rows too; refused for another reason → `invalid`. "This Space uses the account vault" or a 409 ends the whole call with that error; what was saved stays. | R:243-257 |
| I6 | Without `scope` the vault resolved at the start holds for the whole call. If the person's choice changes between two rows: 409 "Vault changed while saving; retry". | R:192-194, 233; `vault-save.ts:196-200` |
| I7 | One map of user names per call (key = id and sealed text), so that each saved login is opened once. | R:198; `vault-save.ts:78-82` |
| I8 | Each saved row: event `credential.created` with `procedure` `vault.import`, `kind` `vault_credential`, `scope`. | R:237-242 |
| I9 | Answer `{added, skipped: {notHttps, noPassword, duplicate, invalid, limit}, notSaved: [{index, reason}]}`; `index` counts from 0 in the rows sent. | M:30-53 |
| T1 | `record_item_use(use)`: audit event `credential.used`; actor type `bot` with id and name; space; `userId` = the vault's owner; target type `vault_credential`, id, label = item name; run and thread when there are some; metadata `tool`, `scope` (`space`, `account`), `name`, `kind`, `site` when there is one. It never fails for the caller. Where the rows go: ORG-1 A8, A9. | T:15-42 |
| T2 | `activity` `{name, scope?}`: first the item must be the caller's, else 404 "Credential not found". Then the newest 40 events `credential.used` of this item id in all organizations, newest first, equal times by `id` descending. | T:46-66 |
| T3 | A use can have two rows (ORG-1 A9). A row without `targetLabel` is dropped when a row **with** one exists for the same time, actor, run and thread; each such row cancels one. Rows with a label are never merged. Then the first 20. | T:67-88 |
| T4 | Answer per use: `at`, `botName` (the label, else empty), `site` (text, else null), `chat` `{title}` = the group's, else the bot's name, only when the thread belongs to the caller, else null. | T:89-111 |
| B1 | `botSecrets/*` `{botId, …}`: the bot must be one the caller may read (the rule of `bots/get`, with its answer for an unknown one). After that they act as `vault/list`, `put`, `remove` on the vault this space uses, for all bots; the bot id has no further effect. `put` here requires a name. | R:914-933; `packages/contracts/src/bots/bots-rpc.ts:291-325` |
| G1 | `agentSecrets/*`: only the owner of the space, else the 403 of `require_owner`. They show command variables of the owner's own vault, the one this space uses. | G:43-44 |
| G2 | `list`: items of kind `command` whose variable is allowed and matches `^[A-Z_][A-Z0-9_]{0,63}$`, ordered by item name. `{id, name, createdAt, updatedAt}`: `id` = the item's name, `name` = the variable. | G:31-53 |
| G3 | `put` `{name, value}`: `name` trimmed and of that pattern, value 1 to 16,384. An item that exports this variable is replaced; else a new one with the lower-cased name. A name that is none for the vault (it starts with `_`): 400 "Variable names must start with a letter". Not found after saving: 409 "Variable was not saved". | G:55-82 |
| G4 | `remove` `{id}`: not an item of kind `command`: 404. Else `{ok: true}`. | G:84-97 |

## Access

Own vault only, as in ORG-16. `activity` reads audit rows of organizations the caller may not read; this is right because the item id was found in their own vault in the same request. Use `system_tx` and no other filter than the item id.

## Transactions and order

`reveal`: no transaction around opening the value. `import`: one ORG-16 save per row, no outer transaction. `activity`: one read.

## Build steps

1. `crates/db/src/vault/activity.rs`: `record_item_use(pool, ItemUse)`, `list_item_uses(pool, &scope, name) -> Option<Vec<VaultUse>>`.
2. `reveal.rs`, `import.rs`, `activity.rs`, `legacy.rs`.
3. Match arms and the allow list.

## Acceptance tests

1. `reveal` without, with an old and with a recent confirmation; with an API key; the item list before and after is the same. (V1 to V4)
2. `reveal` of each kind; after `restart()` the same. One event per call, none for a 403 and a 404. (V3, V4)
3. Import of 12 rows that meets every reason, two equal logins in one call, one that is already saved and whose user name only has blanks around it (`vaultLoginKey` trims, and keeps upper and lower case), the thousandth item in the middle. Counts, indexes and the list agree. (I1 to I9)
4. `3.14`, `https://example.com./login`, `example.com, http://a.example`, `user:pw@example.com`, `intranet`. (I2)
5. The person starts own credentials between two rows (a second connection does it): 409, the earlier rows are in the old vault. (I6)
6. Activity: a guest's use with two rows gives one entry; two sites at one time give two; a use in someone else's chat has `chat: null`; another person with an item of the same name sees nothing. (T2 to T4)
7. `botSecrets/*` with a bot of another space: the answer of `bots/get`; with an own bot the same items as `vault/list`. (B1)
8. `agentSecrets`: owner, member, guest; `NETBIRD_SETUP_KEY` finds `netbird-setup-key`; `_X` refused; a login's name cannot be removed here. (G1 to G4)
9. No value in any log line, event or error of tests 1 to 8.

## Traps

- The user names of an import are compared as the apps do it; `vaultLoginKey` is `JSON.stringify([origin, username.trim()])` (M:311).
- V1 comes before reading the input's item, not after: the answer must not depend on whether the name exists.
- T3 needs 40 rows to give 20.

## Open points

None.
