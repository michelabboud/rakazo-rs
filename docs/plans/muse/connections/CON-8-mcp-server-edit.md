# CON-8 · Editing an MCP server; further accounts at one server

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1, CON-5, CON-6 (`prepare_server`, `insert_server`, `begin_check`) |
| Grade | C — decides which stored credential follows a server to another address |
| Size | about 1,250 new lines without tests |
| Files you may create or edit | `crates/adapters/src/mcp/oauth/material_update.rs`, `crates/db/src/mcp_server_update.rs`, `crates/db/src/mcp_server_accounts.rs`, `bins/api/src/rpc_mcp_edit_pg.rs`, `bins/api/src/mcp_args_migration.rs`, `bins/api/tests/pg_mcp_edit.rs` |
| Shared lines | `crates/adapters/src/mcp/oauth/mod.rs`: `pub mod material_update;` · `crates/db/src/lib.rs`: `pub mod mcp_server_update; pub mod mcp_server_accounts;` · `bins/api/src/lib.rs`: `pub mod rpc_mcp_edit_pg; pub mod mcp_args_migration;` · `bins/api/src/app.rs`: mount, and one line that starts Z1 in the background · `bins/api/src/pg_procedures.rs`: `mcp/servers/update`, `mcp/servers/save`, `mcp/servers/addAccount` |

## Scope

The three procedures above, with what they do to stored credentials, OAuth grants and the accounts of a server. The start-up pass that moves old arguments out of the column `args`.

Not here: choosing spaces for a server (CON-9), bots only (CON-1 `agents`), sign-in (CON-6).

## Today in Rust

In memory in `bins/api/src/rpc_mcp2.rs`. Reuse `account_slug` (1069) and `short_hash` (1057) after checking them against A3.

## Tables

`mcp_servers`, `secrets`, `bot_mcp_servers`, `action_approval_rules` (model `ActionApprovalRule`: `spaceId`, `createdByUserId`, `effect`, `matchKind`, `matchValue`), `user_action_approval_rules` (model `UserActionApprovalRule`: `userId`, …). Take the exact table and index names from `schema.prisma`.

## Behaviour

`R` = apps/api/src/routes/mcp.ts, `M` = apps/api/src/integrations/mcp-material.ts, `A` = apps/api/src/routes/mcp-server-accounts.ts.

### The new material: `update_material(stored, config, {endpoint_changed, command_changed})`, a pure function

| Id | Rule | TS |
|---|---|---|
| U1 | Client left out → the stored one stays. `null` → removed. Sent → U2. After a change of address: sent → taken as new, without anything of the old one; left out → stays only if it is bound to an authorization server, else removed. | M:53-64, 190-191 |
| U2 | A client with the same `clientId`, and no `authorizationServer` or the bound one, takes secret, scope, extra parameters and binding that were not sent from the stored client; an empty `scope` or `authorizationParams` clears it. Another id or another server inherits nothing. | M:171-229 |
| U3 | If nothing differs, the client counts as unchanged. A changed or removed client, or a changed address, drops `oauth`. | M:66-73, 211-218 |
| U4 | Change of address: the static `secret` goes; towards a local server also `headers`, towards a remote one also `env`. | M:75-80 |
| U5 | Arguments: local only; sent and not empty, or the command changed → the sent ones; otherwise the stored ones. | M:81-87 |
| U6 | `clearCredential: true` → only arguments, client and grant remain. | M:88-98 |
| U7 | An empty value for a header, variable or file keeps the stored value of that name. After a change of address it does not: such headers are left out, variables stay empty. | M:100-115 |
| U8 | `env` and `headers` are replaced as a whole; `files` left out → the stored ones stay. | M:116-121, 151-158 |
| U9 | Result: `Keep` (write nothing) or `Store(material)`. Neither stored nor sent credentials: material with one of the keys `env`, `headers`, `files` → `Store({})`; a dropped grant → `Store(rest without args)`; else `Keep`. Empty `env` and `headers` are removed from what is stored. `Store({})` means: delete the secret row, `secretId` null. | M:37-47, 123-168 |
| U10 | Keys that this function does not know (`oauthGeneration`, later ones) stay. | M:74, 151 |

### Saving: `update {id, config, expectedRevision?}`, `update {id, secret}`, `save {id, config, expectedRevision?, access}`

| Id | Rule | TS |
|---|---|---|
| S1 | The server must be changeable (CON-1 A3), else NOT_FOUND. `expectedRevision` differs → CONFLICT `This server changed. Reopen it to edit credential files.` | R:218-242 |
| S2 | Form `{id, secret}`: everything else stays, stored headers too. A local server → BAD_REQUEST `A remote MCP server is required`. | R:256-272 |
| S3 | An address counts as changed by its normalised form; a change of transport counts for material and moves. Then CON-6 I3 for the new address and, for a personal server, CON-6 C4 (leaving out this server). | R:273-287 |
| S4 | New config local → CON-6 I4 in full. The old one local and the new one remote → administrator only. | R:288-293 |
| S5 | Old rows keep arguments in the column `args`: they count as stored arguments. After any save the column is `[]`. | R:294, 400; M:30-35 |
| S6 | The stored credential cannot be opened (store down) and the address changes or something must be stored → that error is the answer, except with `clearCredential`. It opens but is not a JSON object: it counts as empty; with a new address the row is cleared. | R:300-313; M:259-278 |
| S7 | Material to store for a local server: CON-6 I3 for its bound issuer and CON-6 I5 over the merged values. | R:314-321 |
| S8 | *Move* = the data goes somewhere else: address or transport changed, command changed, or for a local server: sent arguments differ, stored `env`, `files` or bound issuer differ. A move needs CON-1 P5 for the server and the accounts moving with it. | M:232-256; R:345-346 |
| S9 | In the transaction the server is read again; revision, secret id, address or ciphertext changed → prepare again, 5 times in all, then CONFLICT `MCP credentials changed; retry`. | R:348-368, 472 |
| S10 | A new slug: personal → CON-1 N1 for the spaces where the server is available; organization → its unique index. Unique violation → CONFLICT `An MCP server with that name already exists.` | R:338-346, 372-380, 454-459 |
| S11 | Written: all fields of the config, `hasArgs`, key maps `env`, `files`, `headers` that follow the stored material, `revision + 1`, health back to `unknown` with empty fields. On `Keep` the `files` map stays; the `headers` map follows the input, without empty ones after a change of address. | R:391-439 |
| S12 | The old secret row is deleted in the same transaction when a new one is stored or the credential is cleared. The new row's owner is CON-1 A5. | R:381-390, 440-446 |
| S13 | `save`: `access.allBots` is written for personal servers only. `allBots: false` → CON-1 G2 in the same transaction; `true` → assignments stay. | R:429-430, 447-451 |
| S14 | After the commit: events, then `begin_check` for the moved accounts (A9) and the server. A check that cannot start is logged; the answer is the saved server. | R:460-469 |

### Accounts

| Id | Rule | TS |
|---|---|---|
| A1 | `addAccount {id, name 1–60, headers, oauthClient?, expectedEndpoint?, expectedTransport?}`: only the person's own server usable here. Local, without address, itself an account, or from a plugin → BAD_REQUEST `This MCP server cannot have other accounts.` Added in another space → BAD_REQUEST `Add accounts to this MCP server from the Space it was added in.` | A:113-131 |
| A2 | With credentials sent (a header value or a client) the expected address and transport must match, else CONFLICT `This server's address changed. Reopen the account and try again.` | A:132-141 |
| A3 | Slug: `<parent>-<own>`. Own = slug of the name cut to 40, or without a Latin letter or digit `account-` + first 10 hex of SHA-256 of the trimmed, NFKC, lower-cased name. Over 63 characters the parent is cut and gets `-` + 6 hex of its own hash. Name: parent name cut to 117 − length, trimmed, then ` (<name>)`. | A:39-53, 142-145 |
| A4 | Description, transport, address, `verbatimResults`, `enabled`, availability and `allBots` are the parent's. Headers of the parent are never copied. | A:142-155, 187-192 |
| A5 | Under the locks the parent is read again; space, slug, transport or address changed → CONFLICT: A2's text if credentials no longer fit, else `This MCP server changed. Try again.` | A:163-186 |
| A6 | Then CON-1 P4 for the new id. | A:194 |
| A7 | The person's assignments of the parent are copied, in all spaces and for archived bots, with their tool limits. | A:197-214 |
| A8 | The person's approval rules of kind `tool` and `connection_tool` that are not `always_allow` are copied, space rules and personal ones: tool names get the account's prefix (comparison without case), a `connection_tool` value names the account and loses its revision. Existing rules stay. | A:55-101; packages/contracts/src/integrations/approvals.ts:42-66 |
| A9 | Moving the parent (S3) moves its accounts in all spaces: grant, token and header values are dropped by the rules U1–U9 with empty headers sent; revision + 1; health reset. An account that was added, removed or changed meanwhile → prepare again (S9). Accounts in a paused space are not checked afterwards. | A:286-404, 459-540 |
| A10 | Account and address changed in the form: with credentials → A2's text; without → the parent's address is kept silently. A transport change on an account → BAD_REQUEST `This account uses its server's address. Change it on the server.` A parent with accounts to local → BAD_REQUEST `This MCP server has other accounts. Remove them before running it as a command.` | A:259-279, 293-311 |
| A11 | If one account's credential cannot be opened, nothing is written, the save fails. | A:317-326 |

### Old arguments (start-up pass)

`Z` = apps/api/src/integrations/mcp-args-migration.ts.

| Id | Rule | TS |
|---|---|---|
| Z1 | Every API process runs it once after the start, in the background; it may run beside another process and again later. 100 rows at a time by `id` upwards: `args` not `[]` and no organization; rows without person or space are skipped. | Z:8-41 |
| Z2 | Per row, before the transaction: open its secret (none = empty material; not a JSON object → `Stored MCP credentials are not a JSON object`), set `args` from the column only if the material has none, seal as a new secret. | Z:47-60, 101-113 |
| Z3 | Transaction: material lock; row and secret read again; revision, secret id or ciphertext changed → leave it, the save did it. Else insert the secret (owner as the old one, else CON-1 A5; kind `mcp`), set `args = []`, `hasArgs`, `secretId`, delete the old secret row. `revision` stays. | Z:61-92 |
| Z4 | One failing row is logged with its id only, `mcp server arguments move failed`, and the pass goes on. The log never has a parse error or a value. | Z:93-96, 101-102 |

## Access

`update`, `save`: owner; owner or admin of the organization for its servers; else NOT_FOUND `Resource not found`. `addAccount`: the owner of the server only, also not an administrator of the organization. Work in other spaces of A7–A9 is limited by `userId` and `accountOfId` in the SQL itself.

## Transactions and order

1. Read server and secret (short transaction). 2. Open, check addresses, build, seal: no transaction. 3. One transaction: names (only if the slug changes) → `mcp-endpoints` of the organization and C4 again (only its server with a new address) → tool slots (S8) → material locks of server and accounts, ids ascending → rows → secret row `FOR UPDATE` → accounts → server → bots. 4. Commit, then events and checks.
`addAccount`: names → Space policy (shared) → material lock of the parent → parent `FOR UPDATE`.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- A `rakazo_db::system_tx` when accounts or assignments in other spaces can change (A7 to A9) and for the start-up pass Z1 to Z4; otherwise `Tenant`. In the system context every statement names `userId` or the organization.
- Order: new secret, server, then the old secret is deleted. Unique keys as CON-1. `updatedAt` of `mcp_servers`, `bot_mcp_servers` and `space_policies` has no default: set it on insert and on update from the database clock.
- Restricted login test: `save` of a server used in two spaces changes both; a server of another member stays.

## Build steps

1. `material_update.rs`: U1–U10 and S8 as pure functions with table tests taken from `apps/api/src/integrations/mcp-material.test.ts`.
2. `mcp_server_accounts.rs`: `account_moves(conn, person, parent)`, `apply_moves(tx, …) -> Option<Vec<McpServerRow>>`, `copy_assignments`, `copy_tool_rules`.
3. `mcp_server_update.rs`: the transaction of step 3 returning `Saved`, `Changed` (again) or an error.
4. Handlers; both `update` forms are told apart by the key `config`.

## Acceptance tests

Must exist and fail before the run: 1–5, 8, 11. The fixture runs two servers, "old" and "new", that record every header they receive.

1. Change of address with secret, header values, grant and unbound client stored, all sent empty: "new" receives none of them, the stored row has none of them. (U1, U3, U4, U7, S3)
2. The same address with a `/` more: everything stays. (S3)
3. Same client id with empty secret: kept. Other client id or other issuer: secret, scope and parameters are gone, the grant too. (U2, U3)
4. Every line of U5–U9 as a table test; unknown keys stay. (U5–U10)
5. Edit during a token renewal: the renewed grant is not lost and the edit arrives; five conflicts in a row give S9's text. (S9)
6. `expectedRevision` old → S1's text, nothing changed.
7. Local ↔ remote: administrator only, `env` or `headers` of the other side gone. (S4, U4)
8. A space that names this server in its list and belongs to someone else: a new address is refused; a new name is not. (S8)
9. Secret store down: rename works, a new header fails, `clearCredential` works. (S6)
10. `save` with bots: only those; removed bot's card `pending`; foreign bot undoes the whole save. (S13)
11. Two accounts, one in another space: after the move both have the new address, no old value, one check each; an account added in between is moved too. (A9)
12. `addAccount`: name, slug for `Work`, for a Japanese name, for a parent slug of 60 characters; copied limits in two spaces; a rule "deny" copied, "always allow" not. (A3, A4, A7, A8)
13. Account form opened before the move: with a header → A2; without → saved with the parent's address. (A10)
14. Organization server: admin edits, member NOT_FOUND, two admins at once move two servers to one address → one refused. (S1, S10)
15. Row with arguments in `args`: after an edit the column is `[]`, the arguments are in the material, `hasArgs` true. (S5)

16. Z1–Z3: a row with and one without a secret; a save between reading and writing → nothing changed by the pass; a second pass changes nothing.
17. Z4: a broken secret in the first of 101 rows → 100 are moved, the log has the id and no content.

## Traps

- U7: after a change of address `env` values sent empty stay in the material as empty text, headers do not.
- The `headers` map of S11 is not always the input: compare with the stored material.
- The check of S14 uses the saved revision; a later edit has its own check.
- `verbatimResults` left out keeps the stored value (contracts/src/integrations/mcp.ts:208-209).
- `{id, secret}` carries no `description` etc.; do not fall into defaults of I1.

## Open points

- None.
