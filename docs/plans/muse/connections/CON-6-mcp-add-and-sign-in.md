# CON-6 · Adding an MCP server, signing in to it, the deployment's default clients

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1, CON-2 (`check_card`, `approve_assignment`), CON-5, CON-7 (`probe`, `write_health`), ORG-1 (`rakazo_db::security_events`) |
| Grade | C — stores credentials, starts and ends sign-ins |
| Size | about 1,100 new lines without tests |
| Files you may create or edit | `crates/db/src/mcp_server_insert.rs`, `crates/adapters/src/mcp/{server_input,background_check}.rs`, `crates/adapters/src/mcp/oauth/default_clients.rs` (add saving), `bins/api/src/{rpc_mcp_add_pg,rpc_mcp_oauth_pg}.rs`, `bins/api/tests/pg_mcp_add.rs`, `bins/api/tests/pg_mcp_sign_in.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod mcp_server_insert;` · `crates/adapters/src/mcp/mod.rs`: `pub mod server_input; pub mod background_check;` · `bins/api/src/lib.rs`: `pub mod rpc_mcp_add_pg; pub mod rpc_mcp_oauth_pg;` · `bins/api/src/app.rs`: the two mounts · `bins/api/src/pg_procedures.rs`: the ten names below |

## Scope

`mcp/servers/create`, `createForBots`, `createForOrganization`, `connect`; `mcp/oauth/begin`, `complete`, `disconnect`; `mcp/defaultClients/get`, `save`, `remove`. Plus three functions used later: `prepare_server` and `insert_server` (CON-8, CON-14, CON-23) and `begin_check` (CON-8).

Not here: further accounts and editing (CON-8), the OAuth protocol itself (CON-5), the page `/mcp/oauth/callback` of the web client (it calls `oauth/complete`), a bot adding a server in a run (CON-23).

## Today in Rust

All ten answer from memory in `bins/api/src/rpc_mcp2.rs`. Reuse its validators (`validate_config` 876, `validate_headers` 702, `validate_env_map` 727, `validate_oauth_fields` 762, `validate_access` 809, `derive_slug` 1034): make them `pub(crate)`, change nothing else in that file.

## Tables

As CON-1 and CON-5. `integration_provider_configs` (`id`, `ciphertext`, `updatedAt`), row `mcp-oauth-default-clients`.

## Behaviour

`R` = apps/api/src/routes/mcp.ts, `S` = apps/api/src/integrations/mcp-servers.ts, `D` = apps/api/src/integrations/mcp-default-clients.ts, `K` = packages/contracts/src/integrations/mcp.ts.

### What is accepted

| Id | Rule | TS |
|---|---|---|
| I1 | Input limits: `slug` `^[a-z0-9][a-z0-9_-]{0,63}$`; `name` 1–120; `description` ≤ 2,000; ≤ 32 headers, value ≤ 4,096; ≤ 32 environment entries, name `^[A-Z_][A-Z0-9_]*$`, value ≤ 4,096 (`At most 32 environment variables are allowed`); ≤ 8 files of ≤ 65,536; ≤ 64 arguments of ≤ 2,048; `command` 1–512; `secret` ≤ 16,384. Files: `At most 8 credential files are allowed`. Defaults: `enabled` true, `verbatimResults` false, empty lists. | K:135-141, 203-215, 278-311 |
| I2 | OAuth client: `clientId` trimmed 1–512, `clientSecret` 1–4,096, `scope` ≤ 2,000, `authorizationParams` ≤ 1,000, refused with `Extra authorization parameters cannot set the OAuth flow's own parameters` when it names one of them. A local server's client must also name `authorizationServer`. | K:216-280 |
| I3 | Remote: the address passes CON-3's URL rules, with a name lookup. Unknown host → BAD_REQUEST `Connector URL host could not be found`. A credential in the query → BAD_REQUEST `Put <name> in a header instead of the server URL`. | S:221-235; packages/adapters/src/mcp/remote-mcp.ts:586-589 |
| I4 | Local: first CON-4's refusal text (BAD_REQUEST), then only administrators: FORBIDDEN `Only admins can add local MCP servers`. Then I5, then I3 for the client's `authorizationServer`. | S:201-219, 423-429 |
| I5 | Templates, BAD_REQUEST, first hit wins, files before references: `<KEY> is set as both an environment variable and a credential file` · `<label> references unknown OAuth field {{oauth.<x>}}` · `<label> uses {{oauth.<x>}}, which needs an OAuth client`. Label: `Environment variable <KEY>` or `Credential file <KEY>`; environment first, in input order. | S:240-269 |
| I6 | Stored material: nothing to store → no secret row. Otherwise `secret`, `env` and `headers` (both always present, possibly empty), `files` and `args` only if not empty, `oauthClient` with snake_case keys, its `authorization_server` normalised. | apps/api/src/integrations/mcp-server-tool.ts:67-119 |

### Creating

| Id | Rule | TS |
|---|---|---|
| C1 | `create`: CON-1 P3 without keys first. Then prepare (I1–I6), then one transaction. The server is available in all spaces and for all bots. | R:183-216, 565-567 |
| C2 | `createForBots {config, botIds ≤ 500}`: as C1 but not for all bots; the bots are chosen by CON-1 G2 in the same transaction. A foreign bot undoes everything. | R:203-205, 568-570 |
| C3 | `createForOrganization`: the space's organization, caller owner or admin, else FORBIDDEN `Only the organization's owner and admins can do that`. Row without person and space, `allBots` true, secret owned by the organization. | R:190-193; S:465-480 |
| C4 | Before the insert, in the transaction: an organization server at the same address (normalised comparison), reachable from this space → CONFLICT `Your organization already added this MCP server.`, code `MCP_SERVER_IN_ORGANIZATION`. For C3 this runs under the owner lock `mcp-endpoints` of the organization. | S:449-460, 546-558; packages/db/src/spaces/organization-items.ts:172-193 |
| C5 | Personal: CON-1 N1 for all spaces. A unique violation of slug → CONFLICT `An MCP server with that name already exists.` | S:461-462; R:209-214 |
| C6 | Then CON-1 P4 with the new id: in a space that limits tools an owner's new server is allowed by it, another member is refused and nothing is stored. | R:204 |
| C7 | Answer: the DTO after `begin_check` (H1). | S:514-521 |

### Connect

| Id | Rule | TS |
|---|---|---|
| N1 | `connect {name, endpoint, botId?, redirectUri?, client?, capturesLoopback?}`. Config: `streamable_http`, slug `integration-` + 8 characters of a new id, trimmed name, no credentials. | R:574-580; packages/core/src/integrations/mcp.ts:12-19 |
| N2 | In one transaction under the owner lock `mcp-connect` of the person: the oldest usable, enabled server that is nobody's further account and has the same normalised address is taken; organization servers count. None → insert as C1. Two connects at once share one server. | R:584-609 |
| N3 | Then CON-1 P4 for the server, new or found. | R:610 |
| N4 | After the commit: new → `begin_check`; found → its DTO as it is. Then sign-in as O1. | R:614-628 |
| N5 | Result other than `authorization_required` and a `botId` → the bot gets the server now (CON-2 P1 without a chat). With `authorization_required` the bot gets it in O5. | R:629-630 |
| N6 | Answer `{server, signIn}`. A failed sign-in start leaves the server saved; the error is the answer. | R:614-632 |

### Sign-in

| Id | Rule | TS |
|---|---|---|
| O1 | `redirectUri`, when sent, must equal `<web origin>/mcp/oauth/callback` after normalising, else BAD_REQUEST `The sign-in address does not match this server's configuration.`, code `MCP_OAUTH_REDIRECT_MISMATCH`. Without it the same address is used. | R:476-493 |
| O2 | CON-1 P3 with the server's keys. | R:495-498 |
| O3 | Organization server and the caller does not manage it: connected → `{status:"already_connected"}`; status `none` → `{status:"authorization_not_requested"}`; else C3's refusal. | R:499-504 |
| O4 | CON-5 `begin`. Its error "client required" is also written as health `error` with the same text, for the revision that was tried, and then returned. | R:505-519 |
| O5 | `oauth/begin {serverId, card?, client?, …}`: with a `card` CON-2 `check_card` first. The card is stored in the session only for `client: "exact"`. | R:909-919 |
| O6 | `oauth/complete {sessionId, code, state}`: CON-5 `complete` with the checks CON-1 P3 (before the session is used) and P4 (in the transaction that stores the grant). | R:920-927 |
| O7 | Then the stored card, else the stored bot, gets the server through CON-2 P1. NOT_FOUND there is ignored; any other error is the answer, the grant stays. | R:930-935 |
| O8 | Then health `unknown` without text for the new revision, then `begin_check` in the background if the revision is still that one. Answer `{ok:true}`, not waiting for the check. | R:938-955 |
| O9 | `oauth/disconnect {serverId}`: organization server → only its managers (C3's refusal). CON-5 X1, then health `unknown` with `Connect this server's account to check it.` for the new revision. Unknown server → `{ok:true}`, nothing written. | R:957-982 |

### The check after saving

| Id | Rule | TS |
|---|---|---|
| H1 | `begin_check(row, actor)`: disabled server, or a caller the space does not allow to use it → row unchanged, nobody is contacted. Still waits for a sign-in (CON-1 D7) → health `unknown` + pending text. Local → health `installing` at once. Then the check runs in the background with its own database connections; the answer does not wait. | S:390-422 |
| H2 | The check itself: a remote server without any credential, client, default client or header, not signed in, is first asked through CON-5 D10. Client required → health `error` with CON-5's constant text for "no dynamic client registration"; nothing else is sent. Otherwise CON-7 `probe`. A fault → `error`, `Could not check this MCP server`. | S:332-385 |

### Default clients

| Id | Rule | TS |
|---|---|---|
| F1 | Only administrators of the deployment, else FORBIDDEN `Admins only`. | D:40-47; apps/api/src/auth/admins.ts:17-19 |
| F2 | Answer `{clients:[{issuer, clientId, secretSaved, servers, scope|null, authorizationParams|null}], fromEnvironment}`. No secret. `fromEnvironment` is true when nothing is saved and the environment supplies clients. | D:26-47 |
| F3 | `save`: key is the normalised issuer. An empty secret keeps the saved one only for the same `clientId` at the same issuer. `servers` (1–100) are cut to their origin. The whole set passes CON-1 F2 with source name `Default client`; its text → BAD_REQUEST. | D:53-79, 99-107; K:260-264 |
| F4 | The first save replaces the environment's clients, it does not add to them. `remove` of the last one deletes the row: the environment applies again. Removing from nothing changes nothing. | D:81-92, 108-109, 135-138 |
| F5 | The stored value must be the one read at the start, else CONFLICT `The default clients changed. Try again.` SERIALIZABLE, repeated on 40001/40P01. | D:123-145 |
| F6 | Security event `credential.created` (nothing saved before), `credential.changed` or `credential.deleted`, metadata `{procedure:"mcp.defaultClients", kind:"mcp_oauth_default_clients"}`. | D:149-154 |

## Access

| Procedure | Who | Otherwise |
|---|---|---|
| create, createForBots, connect | any full member; guests as CON-1 P3 decides | FORBIDDEN (P3 text) |
| createForOrganization | owner/admin of the space's organization | C3 |
| oauth/begin | whoever may use the server; O3 for organization servers | NOT_FOUND `Resource not found` |
| oauth/complete | the person and space that began | CON-5 E1 |
| defaultClients/* | administrators | F1 |

## Transactions and order

- Address checks and sealing come before the transaction. In it: `mcp-endpoints` (C3) or `mcp-connect` (connect) → names → Space policy → insert. Same lock keys as TS (CON-1).
- The only network call inside a transaction is the one CON-5 names. `begin_check` starts after the commit.
- Secret row id is made before sealing; the row is inserted in the same transaction as the server.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- As CON-1 and CON-5. C5 for further spaces is a `rakazo_db::system_tx` (CON-1 N1). Order: secret, server, further spaces, assignments.
- `updatedAt` of `mcp_servers`, `bot_mcp_servers` and `integration_provider_configs` has no default: set it on insert and on update from the database clock. The last table has no row security.
- A unique violation of `(spaceId, userId, slug)` or `(organizationId, slug)` gives C5's CONFLICT; every other constraint is a server error.
- Restricted login test: create with two spaces; createForOrganization as owner and as member.

## Build steps

1. `server_input.rs`: `prepare_server(cfg, env, is_admin, resolver) -> Result<PreparedServer, ConnectionSetupError>`; pure parts I5, I6 with unit tests.
2. `mcp_server_insert.rs`: `insert_server(tx, actor, &PreparedServer, InsertOptions { availability, all_bots, organization_id, account_of_id }) -> McpServerRow`. The options are what CON-8 and CON-23 need; a bot's own import passes no availability and then C4 and C5 are skipped (S:455-462).
3. `background_check.rs`: `begin_check`, `check_server`.
4. The two handler files.

## Acceptance tests

Must exist and fail before the run: 1, 3, 5, 6, 8, 10, 12.

1. `create` with header, secret and client: the answer has names only; the stored row opens to exactly I6's JSON, sealed with its own id. (C1, I6)
2. Each text of I3–I5 once; nothing is stored and the fixture server saw no request. (I3–I5)
3. Local server: non-administrator refused; administrator with a command outside the list refused. (I4)
4. `createForBots` with a bot of another space: refused, no server, no secret row. (C2)
5. Organization: member refused; admin ok; then the same address by `create` of a member → code `MCP_SERVER_IN_ORGANIZATION`, also with a `/` more. (C3, C4)
6. Space that limits tools: member's `create` and `connect` refused and nothing stored; owner's stores and adds the key. (C6, N3)
7. Same slug → C5's text.
8. Ten `connect` calls at once to one address: one server row. (N2)
9. `connect` to a server without sign-in: `authorization_not_requested`, the bot has the server; with sign-in: the bot has it only after `complete`. (N5, O7)
10. `begin` → API restart → `complete`: grant stored, health reset, check ran once; a second `complete` is refused. (O6, O8)
11. Card dismissed between begin and complete: the grant is stored, no assignment, `{ok:true}`. (O7)
12. Organization server: member's `begin` with each of the three states; member's `disconnect` refused. (O3, O9)
13. `redirectUri` of another origin → O1's code.
14. `disconnect`: health text, then `connect` starts a new sign-in. A check that started before the disconnect does not overwrite the health. (O9)
15. Server without registration: health `error`, answer code `MCP_OAUTH_CLIENT_REQUIRED`. (O4, H2)
16. Default clients: first save hides the environment's; same client with an empty secret keeps it; another client id does not; two administrators at once → one conflict; removing the last brings the environment back; security events written. (F2–F6)
17. Former member and signed out: every procedure.

## Traps

- `new URL(x).href` on both sides of every comparison of addresses; keep the stored `endpoint` as typed.
- `env` and `headers` in the material are present even when empty; CON-8 U9 depends on it.
- O8 must not use the request's cancellation: closing the browser must not stop the check.

## Open points

- None.
