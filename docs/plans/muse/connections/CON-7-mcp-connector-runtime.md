# CON-7 · MCP servers at work: tools of a bot, calls, reuse, health, checking a server

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1, CON-3, CON-4, CON-5, TOOL-1 |
| Grade | C — decides which tools a bot may call and hands credentials to servers |
| Size | about 1,400 new lines without tests |
| Files you may create or edit | `crates/adapters/src/mcp/connector/{mod,failures,sessions,launch,discovery,execute,probe,health,tool_definition}.rs`, `crates/db/src/mcp_runtime.rs`, `bins/api/src/rpc_mcp_check_pg.rs`, `crates/adapters/tests/pg_mcp_connector.rs`, `bins/api/tests/pg_mcp_check.rs` |
| Shared lines | `crates/adapters/src/mcp/mod.rs`: `pub mod connector;` · `crates/db/src/lib.rs`: `pub mod mcp_runtime;` · `bins/api/src/lib.rs`: `pub mod rpc_mcp_check_pg;` · `bins/api/src/app.rs`: mount of the two procedures · `bins/api/src/pg_procedures.rs`: `mcp/servers/test`, `mcp/servers/tools` |

## Scope

`McpConnector`: the list of MCP tools a bot has, one call, sessions kept between calls, the check of a server, the health columns. Procedures `mcp/servers/test` and `mcp/servers/tools`.

Not here: putting the tools into a run, the reconnect card, approvals and questions on screen (CON-18); the lazy list (CON-17, used here through one function); server rows (CON-1); editing (CON-8).

## Today in Rust

- `crates/adapters/src/connectors.rs`: `mcp_tool_name`, `unavailable_tool`, `McpSettings`, `McpStdioTimings`, `McpStdioPolicy` are usable. Its registry works on fixtures; leave it for memory mode.
- `bins/api/src/rpc_mcp2.rs` answers test and tools from memory.

## Tables

- `mcp_servers`: read all launch columns; write only `healthStatus` (`unknown`, `installing`, `ok`, `error`), `healthMessage`, `healthToolCount`, `healthCheckedAt`. Never `revision` or `updatedAt`'s meaning.
- `bot_mcp_servers`: `botId`, `serverId`, `userId`, `spaceId`, `allowAllTools`, `allowedTools` jsonb array.
- `secrets` through CON-1/CON-5.

## Behaviour

TS file is `packages/adapters/src/mcp/mcp-connector.ts` unless named; `mcp/` is that folder.

### Which tools a bot has

| Id | Rule | TS |
|---|---|---|
| G1 | Servers of a bot = its assignments (bot, space, person) whose server is usable and enabled, plus every usable server with `allBots` that it has no assignment for (then all tools are allowed). | 476-560; mcp/mcp-tool-permissions.ts:20-46 |
| G2 | When a personal server and an organization server have the same slug, the personal one is used. | 476-560 |
| G3 | Tools are filtered by `allowAllTools` or by exact name in `allowedTools`. Names in the list that the server does not offer: one warning with at most 10 names. | mcp/mcp-tool-permissions.ts:9-17, 53-84 |
| G4 | Tool name `mcp__<slug>__<tool>`. Route JSON: `connectorId "mcp"`, `resourceId` server id, `resourceRevision` revision, `toolName`, `catalogGroup`, and the app address when the tool has one. | 600-660; mcp-tool-permissions.ts:93-95 |
| G5 | A tool named `resume` (trimmed, any case) always needs an explicit answer and is never read-only. | mcp-tool-permissions.ts:87-91 |
| G6 | The group label is the server name with white space and control characters reduced to one blank, cut to the group length, else the slug. Equal labels (any case): sorted by server id, suffix ` (<slug>)`, then ` (<slug>, 2)` … | mcp/mcp-connector.tool-definition.ts:9-42 |
| G7 | A server that cannot be listed gives one stand-in tool `mcp__<slug>__unavailable`, read-only, no arguments, description word for word as in the file, reason cut to 400 characters + `...`. Calling it returns the same error. | mcp-connector.tool-definition.ts:46-65 |
| G8 | A server whose npm package is still being installed: reason `it is still installing its package; its tools will be available on a later turn`. | 560-600 |
| G9 | Listing has 20 s per server (`MCP_DISCOVERY_TIMEOUT_MS`, 0 = none): `did not list its tools within <n>s`. All servers are listed at the same time; one failure never hides another's tools. | 138, 147-152 |
| G10 | Up to the direct limit the tools are given as they are, otherwise as the lazy list of CON-17. | 415-429 |
| G11 | Within a run a server's list is read again at most once, when a name is asked for that the list does not have. | 444-474 |

### Failures, waiting, health

| Id | Rule | TS |
|---|---|---|
| H1 | A failure is *reconnect* (the person must act), *unreachable* (later may work) or a *fault*. Reconnect: code −1, HTTP 4xx other than 408/429, a redirect, an OAuth error other than the three temporary ones, a missing client, an unknown host. Unreachable: 408, 429, 5xx, JSON-RPC −32000…−32099, the OAuth errors server_error / temporarily_unavailable / too_many_requests, connection errors. | 171-225 |
| H2 | After a failed listing the server is not tried again for 30 s, doubling to 5 min. For *reconnect* it is 60 min. A success, a new revision or a new credential ends the wait at once; so does a later `ok` written by another process. | 140-144, 265-270 |
| H3 | A failed listing writes health `error` with the text, then the audit event `agent.tool.completed` named `mcp__<slug>__discovery` with id `mcp-discovery-<slug or all>-<run>-<n>`. | 692-721 |
| H4 | A listing that came from a kept session does not write health. `ok` is written with the tool count; the same content at most once a minute. | 273, 971-991 |
| H5 | `write_health(id, revision?, observed_at?)`: message null for `ok`, else first 2,000 characters; writes only when the revision is still the given one and no newer check is stored. A failure to write is logged, never returned — except inside the transaction of `test`. | mcp/mcp-server-health.ts:46-94 |

### Sessions

| Id | Rule | TS |
|---|---|---|
| S1 | One session per (server, space, person). Two callers at the same moment share one connect. | 1009-1013, 1144-1275 |
| S2 | It is replaced when the server's revision, its secret row or the content of the credential changed, or when the access token it was started with has expired (local servers). | 1144-1275 |
| S3 | If the secret store cannot be reached, a live session stays in use with the warning `MCP secret revalidation failed; retaining the live session`. Without a live session the call fails. | 1144-1275 |
| S4 | A local server without a call for 15 min (`MCP_STDIO_IDLE_MS`, 0 = never) is stopped; remote sessions are not touched by this. | 136, 1015-1044 |
| S5 | A session is kept after a tool error, a refused argument and a JSON-RPC answer; it is dropped after transport errors, timeouts and a lost session. | 235-251 |
| S6 | A call may be repeated once after a changed secret (it never left) and once after the server said it does not know the session. Never in any other case. | 1078-1142 |
| S7 | The secret is read, then the server row is read again: revision changed → `MCP server changed while connecting`, start over. | 1277-1330 |
| S8 | Start-up 30 s for a local server; the package install has its own limit (CON-4). | 135, 297-320 |

### Starting a connection

| Id | Rule | TS |
|---|---|---|
| L1 | Remote: static `secret` → `Authorization: Bearer <secret>` (not doubled when it already starts with `Bearer `), configured headers, else the OAuth provider of CON-5. No endpoint → `MCP endpoint is required`. | 1440-1541 |
| L2 | An expired token that could not be renewed for now → `MCP sign-in could not be renewed yet` (unreachable, not reconnect). | 1440-1541 |
| L3 | The server refuses the token although it is not expired (HTTP 401 or JSON-RPC −32302): CON-5 K9, then one new connect. | 227-233, 1440-1541 |
| L4 | Local: command and arguments from the secret, for old rows from the `args` column; environment and files with the OAuth values filled in (CON-4 F1). | 1277-1440 |
| L5 | Every value of the credential, every file content rule, every start argument and all default client secrets go into the redaction list of that session; every text that leaves the connector passes it. | 322-345 |

### One call

| Id | Rule | TS |
|---|---|---|
| E1 | Checks in this order, each with its text: no route → `MCP route required for <tool>`; no bot → `MCP tools require a bot context`; stand-in → `MCP server "<name>" is unavailable: <reason>` (no reason known: `it could not be started`); assignment read again from the database now, gone or tool no longer allowed → `MCP tool is not assigned to this bot`; the call was approved for another revision → `MCP connection changed before the call could run`. | 723-825 |
| E2 | The answer is the cleaned result of CON-3; a server's own error result is a result, not a failure. | 723-862 |
| E3 | A tool with an app address: after the call the resource is read (10 s) and returned beside the result; its failure never changes the result. Shown only if the server succeeded, the resource has that address and the type `text/html;profile=mcp-app`, and its text is at most 2,000,000 bytes; known credentials are removed from it. Its `csp` is narrowed to at most 32 public https (for connections also wss) names by the rule at the cited lines. Export it as `read_mcp_app`, CON-15 uses it too. | 723-825; mcp/mcp-app.ts:51-95; packages/core/src/integrations/mcp-app.ts:20-65 |
| E4 | Whatever was sent and then lost is reported as not known, never repeated (map to `ToolError::Unknown`). | 1078-1142 |

### Checking a server

| Id | Rule | TS |
|---|---|---|
| P1 | `probe` opens its own session unless a live one exists; two checks of one server at the same time are one. Time: install + start-up + 30 s. It ends with the session closed. | 871-963 |
| P2 | It returns the tools for the permission page: `{name, description (else the name), readOnly, approvalKey: mcp__<slug>__<name>}`; tools that bundle other calls and `resume` are left out. | mcp/mcp-tool-permissions.ts:98-118 |
| P3 | `mcp/servers/test {id}` → health of the server. A server that still waits for a sign-in is not contacted: status `unknown`, message `Connect this server's account to check it.`. Otherwise probe, then store the health only if the revision is the one read at the start and no newer check exists; the stored health is the answer. | apps/api/src/routes/mcp.ts:638-694 |
| P4 | No connector in this process → status `error`, `This server cannot be checked from here.` | routes/mcp.ts:638-694 |
| P5 | `mcp/servers/tools {id}` → `{tools}`; waits for a sign-in → CONFLICT with the pending text of CON-1; a failed check → SERVICE_UNAVAILABLE with its message, else `Could not check this MCP server`. | routes/mcp.ts:695-727 |
| P6 | Health answer: unknown status reads as `unknown`; a stored "does not support dynamic client registration" gets code `MCP_OAUTH_CLIENT_REQUIRED`, but reads as `unknown` with empty fields when a default client now applies. | mcp/mcp-server-health.ts:96-120 |

## Access

| Procedure | Who | Otherwise |
|---|---|---|
| `mcp/servers/test`, `mcp/servers/tools` | owner of the server in this space; for an organization server any member but guests | unknown id, other person's, other space: NOT_FOUND `Resource not found` (routes/mcp.ts:638-727) |
| a local server | as above, and an administrator of the deployment | FORBIDDEN `Only admins can add local MCP servers` (apps/api/src/integrations/mcp-servers.ts:201-208) |

Calls of a bot: the space, person and bot come from the run context only.

## Transactions and order

- No transaction is open during any request to a server. `test`: read → probe → transaction: for an organization server `lock_managed_organization`, then the conditional health update.
- The assignment check of E1 is a plain read right before the call.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant` for reading servers and assignments. The secret of a server whose home is another space is read in a `rakazo_db::system_tx` after the assignment was found in the tenant context, by the ids of that row.
- The health columns do not change `updatedAt`.
- Restricted login test: a bot uses a server that is available here and has its home in another space.

## Build steps

1. `crates/db/src/mcp_runtime.rs`: `bot_servers(pool, space, user, bot) -> Vec<BotServer>`, `current_assignment(...) -> Option<BotServer>`, `launch_row(pool, id, actor)`, `write_health(ex, id, revision, observed_at, HealthUpdate)`.
2. `failures.rs`: `classify(&McpError) -> Failure`, `keeps_session(&McpError) -> bool`; table tests for each code of H1 and S5.
3. `sessions.rs`: map with one `tokio::sync::OnceCell` per start; `with_session(key, |s| …)`, `evict`, `reap_idle`, `close`.
4. `launch.rs`, `discovery.rs`, `execute.rs`, `probe.rs`, `health.rs`.
5. Public: `McpConnector::new(pool, keys, oauth, settings, on_sign_in_lost)` (a callback `(scope, server)`, called when discovery loses a server because only a person can renew its sign-in; CON-18 J1 passes it, the API passes none), `authorized_tools(&ConnectorScope) -> Vec<ConnectorTool>`, `execute(&ConnectorScope, &ConnectorTool route, args, &AbortSignal)`, `probe(server, actor)`, `end_run(run_id)`, `close()`. `ConnectorScope { space_id, user_id, bot_id, run_id, operation_id, revision_bound: Option<i32> }`.
6. The handler file: two thin procedures.

## Acceptance tests

Must exist before the run: 1–4, 6, 9, 12. The fixture server counts connects, lists and calls.

1. Own assignment, all-bots server, server of another person, of another space, disabled server, guest with an organization server: exact tool list each. (G1)
2. Same slug twice: the personal server's tools only. (G2)
3. `allowedTools` with one unknown name: the known tools, one warning. (G3)
4. Assignment removed after listing: the call is refused with E1's text and the server saw no call. (E1)
5. Two servers, one dead: tools of one, stand-in for the other, health `error`; calling the stand-in gives its text. (G7, G9, H3)
6. Revision raised between approval and call → E1's text; without a bound revision the call runs. (E1)
7. Waiting: a second listing inside 30 s does not contact the server; after a new revision it does; 401 waits 60 min. (H1, H2)
8. 50 listings from a kept session: one health write. (H4)
9. Secret replaced while a session is open: the next call uses a new session and the new value. (S2, S7)
10. Secret store down: live session keeps working, without one the call fails. (S3)
11. Connection cut after the call was read by the server: no second call, result unknown. (S6, E4)
12. The server echoes its bearer token and a header value in a result and in an error: both are `[redacted]`. (L5)
13. A local server is stopped after the idle time and started again on the next call. (S4)
14. `test`: ok, broken, waiting for sign-in; a check that ends after the server was edited changes nothing; another person gets NOT_FOUND. (P3, H5)
15. `tools`: the list without `resume`; pending → CONFLICT; broken → SERVICE_UNAVAILABLE. (P2, P5)
16. Restart of the API: health is still there, tools are listed again. (H5)
17. Two checks at once: one connect. (P1)

## Traps

- `allowedTools` can hold values that are not text in old rows; ignore them.
- The wait of H2 is per process. Do not store it.
- Health is shown to every user of an organization server: only sanitised text goes in.
- `ConnectorTool` in `agent_runtime.rs` has no route field. TOOL-1 gives `ToolSpec.route`; this package returns its own struct `McpTool { name, description, input_schema, read_only, explicit_approval, batch, route }` and CON-18 maps it.

## Open points

- Batch and read-only hints of a tool come from `mcpToolFields` (adapters/src/integrations/mcp-tool-metadata.ts). CON-13 owns provider-specific hints; here only the generic ones.
