# CON-1 · MCP servers: who sees, changes and uses them; list, agents, remove

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T6 (`rakazo_db::tenant`, guide, test support), T3 (`pg_procedures.rs`), TOOL-1 (`rakazo_db::audit_events`), CON-P0 |
| Grade | C — access rules and credentials that every later package uses |
| Size | about 1,400 new lines without tests |
| Files you may create or edit | `crates/db/src/space_policy.rs`, `crates/db/src/organization_items.rs`, `crates/db/src/name_claims.rs`, `crates/db/src/secret_rows.rs`, `crates/db/src/mcp_servers.rs`, `crates/db/src/mcp_cards.rs`, `crates/adapters/src/mcp/oauth/{mod,material,default_clients}.rs`, `bins/api/src/rpc_mcp_servers_pg.rs`, `bins/api/src/mcp_dto.rs`, `bins/api/tests/pg_mcp_servers.rs` |
| Shared lines | `crates/db/src/lib.rs`: the six `pub mod` lines · `crates/adapters/src/mcp/mod.rs`: `pub mod oauth;` · `bins/api/src/lib.rs`: `pub mod mcp_dto; pub mod rpc_mcp_servers_pg;` · `bins/api/src/app.rs`: mount · `bins/api/src/pg_procedures.rs`: `mcp/servers/list`, `mcp/servers/agents`, `mcp/servers/remove` |

## Scope

Rules shared by all packages of this folder (Space policy for tools, organization items, names, secret rows, rewriting an approval card), the server answer (DTO) and three procedures: `mcp/servers/list`, `mcp/servers/agents`, `mcp/servers/remove`.

`crates/db/src/space_policy.rs` is shared with ACC-6 (own settings and policy of a space). If it exists when this package runs, use its functions and add only what is missing; if not, create it with the functions P1–P5 under the names `read`, `assert_tool_allowed`, `allow_connected_tool`, `assert_owns_spaces_allowing`, `allowed_server_ids`, `allowed_install_ids`, `connection_allowed`, and ACC-6 adds saving to it.

Not here: adding and signing in (CON-6), editing (CON-8), assignments and the follow-up run (CON-2), checking (CON-7), saving the Space policy itself (ACC-6).

## Today in Rust

- `bins/api/src/rpc_mcp2.rs` keeps servers in memory. Reuse from it without changing behaviour: the validators `validate_slug`, `validate_remote_endpoint`, `endpoint_key`, `validate_headers`, `validate_env_map`.
- `crates/contracts/src/spaces.rs` has the policy types. Nothing reads `space_policies`.
- `crates/db/src/tenant.rs` (T6) sets space and person and locks the membership row.
- `rakazo_auth::secret_seal::{seal_secret, open_secret}`; `rakazo_auth::content_rows::{seal_message_blocks, open_json_located, seal_event_payload}`; writing a message and its event: `bins/worker/src/bot_message.rs:100-230` as a pattern, next `seq` included.

## Tables

- `mcp_servers`: `spaceId?`, `userId?`, `organizationId?` (either person+space or organization), `slug`, `name`, `description`, `transport`, `endpoint?`, `command?`, `args` jsonb (old rows only), `hasArgs`, `env`/`files`/`headers` jsonb (`{KEY: true}`), `secretId?`, `accountOfId?`, `installId?`, `enabled`, `verbatimResults`, `revision` (starts at 1), `health*`, `allSpaces`, `allBots`. Unique `(spaceId, userId, slug)`, `(organizationId, slug)`. Deleting a server deletes assignments, sign-in sessions and further spaces.
- `mcp_server_spaces` (`serverId`, `spaceId`, `userId`): further spaces of a personal server.
- `bot_mcp_servers`, `secrets`, `space_policies` (`restrictTools`, `allowedTools` text[]), `messages`, `events`.

## Behaviour

### Who reaches a server

| Id | Rule | TS |
|---|---|---|
| A1 | Personal server: `userId` = person and (added in this space, or `allSpaces`, or a row in `mcp_server_spaces` for this space). | packages/db/src/spaces/availability.ts:7-16 |
| A2 | Organization server: the space belongs to that organization, the organization is not being deleted, and the person is its member with a role other than guest. | packages/db/src/spaces/organization-items.ts:14-24 |
| A3 | *Usable in this space* = A1 or A2. *Changeable* = A1, or A2 and the person is owner or admin of the organization. | organization-items.ts:83-85, 93-112, 139-143 |
| A4 | The secret of a server may be read by its person (this space or no space on the row), or under A2. | availability.ts:19-21; organization-items.ts:88-90 |
| A5 | New secret row: organization server → organization, no person, no space. Personal → person; space only if the server is in this space alone, else null. | organization-items.ts:158-170 |
| A6 | `lock_managed_organization`: lock the organization's members, then its default space `FOR SHARE` (not deleting), then check the role again. No row → not allowed. | organization-items.ts:123-136 |

### Space policy for tools

| Id | Rule | TS |
|---|---|---|
| P1 | No row, or `restrictTools` false → everything is allowed. Keys: `app:<slug trimmed, lower case>`, `mcp:<id>`, `capability:<id>`. | packages/contracts/src/spaces/space-policy.ts:43-73; packages/db/src/spaces/space-policy.ts:48-59 |
| P2 | Usable by a run = enabled, A1 or A2, and the server id or its `installId` is allowed. | space-policy.ts:73-97 |
| P3 | `assert_tool_allowed(keys)`: allowed, or the person owns the space; else FORBIDDEN `This Space's owner hasn't allowed this tool`. A server to be created passes no keys. | space-policy.ts:210-240 |
| P4 | `allow_connected_tool(tx, keys)`: shared policy lock; allowed → done; not an owner → P3's refusal; an owner → the first key is appended in one UPDATE if absent and fewer than 5,000 are stored, plus audit `space.policy.changed` `{allowedToolAdded}`; list full → `This Space has reached its tool limit`. | space-policy.ts:246-289 |
| P5 | `assert_owns_spaces_allowing(tx, person, keys)`: tool slot locks, then every space that allows one of the keys by name must be owned by the person; else P3's refusal. | space-policy.ts:291-335 |

### Names

| Id | Rule | TS |
|---|---|---|
| N1 | A slug is unique among the person's servers wherever two of them would be seen together, and against servers of every organization the person is a (non-guest) member of, limited to those of the given spaces unless "all spaces". Refusal: CONFLICT `An MCP server with that name already exists in one of these spaces.` | packages/db/src/spaces/name-claims.ts:13-88 |
| N2 | The check takes the owner lock and holds it until the write commits. It reads the person's rows of **all** their spaces; nothing from them appears in the answer. | name-claims.ts:8-11, 43-79 |

### The answer

| Id | Rule | TS |
|---|---|---|
| D1 | Field by field as `mcpServerDto`: `spaceId` falls back to the viewer's space; unknown transport → `streamable_http`; `hasArgs` also for old rows with `args`; keys of env, files, headers only, never values. | apps/api/src/integrations/mcp-servers.ts:58-160 |
| D2 | `oauthStatus`: tokens → `connected`; an `oauth` object without them → `reconnect`; else `none`. `reconnect` reads as `none` for a remote server with a bearer token and health `ok`. | packages/adapters/src/mcp/mcp-oauth.ts:1037-1066; mcp-servers.ts:117-124 |
| D3 | `hasSecret` only if the material holds more than the generation counter. `oauthAuthorizationServer` only for someone who may change the server. `oauthRedirectUri` = `<web origin>/mcp/oauth/callback`. | mcp-servers.ts:53-56, 115-128 |
| D4 | `availability`: `{allSpaces, spaceIds}` with the home space first, no repeats. | availability.ts:29-42 |
| D5 | `logo` by host from a fixed table. | packages/core/src/integrations/mcp-app-logos.ts |
| D6 | Health as CON-7 P6. | packages/adapters/src/mcp/mcp-server-health.ts:96-120 |
| D7 | `awaits_oauth(server, material, summary)`: not connected and (an env or file value uses an OAuth reference, or a client id or default client exists while there is neither a bearer token nor a header). Pending text: `Connect this server's account to check it.` | mcp-servers.ts:187, 311-331 |

### Default clients of the deployment (`packages/adapters/src/mcp/mcp-oauth-default-clients.ts`)

| Id | Rule | TS |
|---|---|---|
| F1 | Source: row `mcp-oauth-default-clients` of `integration_provider_configs` (record id `integration-provider:mcp-oauth-default-clients`), else the environment `MCP_OAUTH_DEFAULT_CLIENTS`. Read on every use. A saved copy that cannot be opened or parsed means "none" and `intact = false`, logged `mcp_default_clients.unreadable` with the error class only. | 212-274 |
| F2 | Parser messages, word for word; the first part is the source (`MCP_OAUTH_DEFAULT_CLIENTS` or `Saved default clients`): ` must be a JSON object keyed by authorization server issuer` · ` keys must be https issuer URLs without credentials, query or fragment` · ` entry "<href>": <path>: <problem>` · ` entry "<href>": servers must be https origins without credentials, path, query or fragment` · ` lists "<href>" more than once`. No value ever appears. Unknown keys refused; `client_secret` ≥ 8 characters; `authorization_params` ≤ 1,000 and none of the flow's own names; `servers` ≥ 1, no `*`, stored as origins without repeats. | 16-103; contracts/src/integrations/mcp.ts:143-168 |
| F3 | A default applies only if the material has no configured and no registered client, the issuer matches exactly, the server's origin is in `servers`, and not (token endpoint on the server's origin while the issuer is elsewhere). Before an issuer is known: any default that lists the origin. | 121-180 |

### Procedures

| Id | Rule | TS |
|---|---|---|
| L1 | `list`: all usable servers (disabled ones too), by name, then creation time. A row that does not fit the schema is left out and logged with its id; the others are answered. | apps/api/src/routes/mcp.ts:531-564; mcp-servers.ts:169-185 |
| G1 | `agents {id, allBots, botIds ≤ 500}`: only the person's own servers (A1). `allBots: true` → the assignments stay as they are. `false` → G2. Answer `{server, assignments}`; assignments without archived bots, oldest first. | routes/mcp.ts:728-762 |
| G2 | Choosing bots: repeats removed; each must be a bot of this space, else NOT_FOUND; archived bots gain nothing and keep what they have; bots no longer chosen lose the assignment and their `connected` cards go back to `pending`. New ones allow all tools. | routes/mcp.ts:139-179 |
| R1 | `remove {id}`: a changeable server. First all its cards that are not `dismissed` become `dismissed` (organization server: in all spaces of the organization, else this space), then the server row goes, then its secret row. | routes/mcp.ts:763-782; packages/adapters/src/mcp/mcp-server-removal.ts:18-81 |
| R2 | An organization server: the role is checked again under A6 inside the transaction. TS checks before it; the stricter form gives the same answers. | — |
| C1 | Changing a card: only blocks of kind `mcp_approval` with this `serverId` change, every other entry of the list is written back as it was, also entries that are not blocks. The event `thread.message.updated` carries `{messageId, role: "bot", blocks}`; its bot is the message's, else the thread's; without one no event is written. | packages/db/src/threads/message-blocks.ts:30-95; mcp-server-removal.ts:37-57 |

## Access

| Procedure | Who | Otherwise |
|---|---|---|
| list | any member of the space; guests see only their own | signed out: the usual 401; former member: as T6's guide |
| agents | owner of the server | NOT_FOUND `Resource not found`, also for organization servers |
| remove | owner; organization owner/admin for its servers | NOT_FOUND `Resource not found` |

## Transactions and order

- Locks, always in this order: owner names (`hashtextextended('names:mcpServer:<person>', 0)`) → Space policy (`'space-policy:<space>'`, shared) → tool slots (`'space-policy-tool:<n>'`, n = first 4 bytes big-endian of SHA-256(key) mod 64, ascending) → material locks (CON-5) → rows. All with `pg_advisory_xact_lock[_shared]`. TS takes the same keys.
- N1, P5 and the organization form of R1 read rows of other spaces. Row security hides them from the request role: a transaction that contains one of them is a `rakazo_db::system_tx` from its start, names person, space or organization in every statement, and returns only yes/no or the changed cards.
- Events are announced after the commit.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant` for everything in one space. Row security separates spaces, not people: every statement names `userId` too. `mcp_servers` of the person in other spaces are visible there only when they are available in this space.
- Checks and keys: `mcp_servers_owner_check` (organization alone, or person and space); unique `(spaceId, userId, slug)` and `(organizationId, slug)`. A violation of a key is a taken name.
- Order of inserts: secret, then server (`secretId` is a foreign key, `SET NULL` when the secret goes). Deleting a server deletes assignments, sign-in sessions and further spaces by foreign key: no own DELETE for them. The secret row does not go with it: delete it in the same transaction. `accountOfId` becomes null.
- `updatedAt` of `mcp_servers` and `space_policies` has no default: set it on insert and on update from the database clock.
- Restricted login test: N1 finds a name in another space of the person; list shows no server of another member.

## Build steps

1. `space_policy.rs`, `organization_items.rs`, `name_claims.rs`: SQL fragments as functions taking `&mut PgConnection` and `Scope { space_id, user_id }`.
2. `secret_rows.rs`: `insert_secret(tx, owner, kind, sealed) -> id`, `read_secret(conn, id, scope)`, `delete_secret(tx, id)`. The id is made first because it is the record id of the seal. Values that are references to a remote store cannot be opened here: answer "secret store unavailable", do not treat them as empty.
3. `material.rs` (type, `has_credential`, `summarize`), `default_clients.rs`.
4. `mcp_cards.rs`: `rewrite_cards(tx, keys, scope, filter, new_status) -> Vec<ThreadEvent>`.
5. `mcp_servers.rs` and the handlers; `mcp_dto.rs`.

## Acceptance tests

Must exist before the run: 1–6, 9.

1. Two people in one space, one organization server, one guest: exact `list` for each. (A1–A3, L1)
2. A server with a further space is listed there and not in a third one; the answer names its spaces. (A1, D4)
3. Organization member cannot remove, admin can; after losing the role the admin cannot. (A3, R2)
4. Limited space: member refused, owner's connect appends the key once; two owners at once give two keys; 5,000 keys → limit text. (P1–P4)
5. Same slug in two spaces of one person: free while apart, refused as soon as they overlap; two parallel claims → one wins. (N1, N2)
6. The answer holds no value of env, headers, files, token, client secret: search the whole JSON for each. (D1, D3)
7. Each status of D2, D7 from stored material written by a TS fixture.
8. A damaged row: the others are listed. (L1)
9. `agents`: foreign bot refused and nothing changed; archived bot; card of a removed bot is `pending`, other blocks of the message are unchanged. (G1, G2, C1)
10. `remove`: cards in two chats `dismissed`, assignment, session rows and secret row gone; a second remove → NOT_FOUND; after a restart the same. (R1)
11. Default clients: each message of F2, saved row wins, broken row reads as none. (F1–F3)

## Traps

- `messages.blocks` is sealed per block except for some keys; change the opened block and seal it again with the space's current key. Search tokens must be written again too.
- `updatedAt` is set by the application, not the database.
- `URL.href` normalises; use `url::Url` and compare the serialised form.

## Open points

- Whether this deployment uses a remote secret store. If `secrets.ciphertext` holds such references, this area needs a reader first (hand over to the account area).
