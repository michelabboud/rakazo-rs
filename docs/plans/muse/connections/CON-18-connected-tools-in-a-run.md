# CON-18 · Connected tools in a run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2, TOOL-4, TOOL-5, TOOL-37; CON-10, CON-17, CON-7, CON-15, CON-24 (`plan_sync`), PAG-19 (`ArtifactFiles` in `ToolDeps`). CON-20, 21, 13 may come later: a connector that is not registered is simply absent |
| Grade | C — acts with a person's accounts |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `bins/worker/src/run_tools/connectors/{mod,runtime,context,source,execute,search,app_card,reconnect_card}.rs`, `crates/db/src/{run_connections,hidden_artifacts}.rs`, `bins/worker/tests/pg_connected_tools.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: one line between `// areas:start` and `// areas:end` · `crates/db/src/lib.rs`: two modules · the place where a run ends (TOOL-8): one call `connectors.end_run(run_id)` |

## Scope

The one registry of all connectors in the worker; which accounts a run has; their tools as `ToolSpec`s; one call; the app card; the card for a lost MCP sign-in; the tool search over held-back tools.

Not here: what a connector does (CON-7, 13, 15, 20, 21), approval and replay (TOOL-5), `find_tool` itself (TOOL-4), `connect_app` and the MCP tools of a bot (CON-23), cloud agents (TOOL-24).

## Today in Rust

`crates/adapters/src/agent_runtime.rs` has `ConnectorTool` without a route; leave it. `bins/worker` offers no connector tool. `crates/adapters/src/connectors.rs` is a registry over fixtures for memory mode; leave it.

## Tables

`connections` (read; update of `status` by C4), `artifacts` (insert), `messages`, `events`, `threads`, `runs`, `space_policies` (read).

## Contract

```rust
// runtime.rs — built once per worker process in register()
pub struct ConnectorRuntime { pub registry: Arc<ConnectorRegistry>, pub settings: Arc<ProviderSettings>, pub mcp: Arc<McpConnector>, pub installed: Arc<InstalledSources> }
// context.rs
pub async fn run_accounts(pool, rt, run: &RunScope) -> Result<Vec<ConnectedAccount>, ToolError>;
pub async fn allowed_context(ctx: &RunToolContext, base: &AppContext) -> Result<AppContext, ToolError>;   // C6
pub async fn connectable(pool, space_id, user_id) -> Result<AppFilter, ToolError>;                       // C7, used by CON-23
// hidden_artifacts.rs — PAG packages may use it for other hidden files
pub async fn store_hidden(deps: &FileDeps, owner: &HiddenOwner, file: HiddenFile<'_>) -> Result<String, AttachError>;
```

CON-7 returns `McpTool`; convert it to `ConnectedTool` (CON-17) in `runtime.rs`. `ToolSpec.route` is `ConnectorRoute` as JSON.

## Behaviour

TS paths are under `packages/adapters/src/`. `R` = runs/assembly/run-assembly-records.ts, `X` = integrations/connection-context.ts, `T` = runs/tools/run-tools-integrations.ts, `Q` = runs/tools/run-tool-request.ts, `S` = tools/tool-search/connector-catalog-source.ts, `K` = mcp/mcp-reconnect-card.ts, `P` = providers/integration/composio/composio-connection-state.ts, `H` = storage/thread-artifacts.ts.

### Registry

| Id | Rule | TS |
|---|---|---|
| B1 | Order of registration: `composio` (if it comes from the process environment as an own provider), `installed`, the configured providers of CON-10, `mcp`. The order decides who keeps a name when two are equal (CON-10 R4). | runs/assembly/run-runtime.ts:239-256 |
| B2 | One runtime per process; CON-10 S9 runs after it was built. Clients, caches and sessions live in it. | runs/assembly/run-runtime.ts:181-269 |
| B3 | `end_run(run_id)` when a run ends in any way: completed, failed, cancelled, paused for a person, lease lost. It never fails. | runs/executor/executor.ts:43; integrations/connector-registry.ts:41-43 |

### Accounts of a run

| Id | Rule | TS |
|---|---|---|
| C1 | Rows: the person's own in this space and those of the space's organization, as CON-1 A1–A3 allow, then filtered by the Space policy with `app:<provider>`. | X:68-86 |
| C2 | If one of the **personal** `composio` rows is `pending` or `error`: ask the provider for the connected apps (CON-10 S8). A failure of that request → as if there were none. | R:489-500; P:30-38 |
| C3 | Kept: every `connected` row. A `pending` or `error` row only if it is personal, `composio`, its app is in the live list (no case) and no `connected` `composio` row has the same app. Others, `revoked` ones always, are left out. | X:9-37 |
| C4 | What C2 found is saved with CON-24 `plan_sync`: to `connected` and to `revoked`, both only `WHERE status IN ('pending','error')`, own person and space. Not when the account list failed (`refs_failed`). A failure is logged, the run goes on. | R:494-500; X:138-176 |
| C5 | Personal accounts first, then the organization's; inside each in the order read. The context carries run id as operation id, space, person, bot, the run's signal. | X:40-62; R:506-516 |
| C6 | **Before every call and every search** the Space policy is read again and accounts whose app is no longer allowed are taken out. | X:88-99; T:57 |
| C7 | Apps a person may connect: all, if the policy does not restrict or the person owns the Space; else only the allowed ones. | X:101-109 |

### Which tools

| Id | Rule | TS |
|---|---|---|
| D1 | Discovery starts when the run starts and runs beside the other preparations. It never fails a run: no answer = no connected tools. One connector that fails is left out (CON-10 R3). | R:548-552 |
| D2 | No connected tools at all in: a run with trigger `created`; a routine on its owner's own computer (`owner_computer_routine` of TOOL-39); a run with trigger `routine` whose client nonce, trimmed, starts with `strategic-initiative:`. | runs/assembly/run-assembly-capabilities.ts:880-921, 930-936; routines/strategic-initiative.ts:20-23, 248-272 |
| D3 | A name equal to a built-in tool: an `installed` tool gets the prefixed name of CON-15; any other is left out. Test against the names of **all** built-in tools, also of those this run does not have. | runs/tools/run-tool-selection.ts:114-124 |
| D4 | `ToolSpec`: name, description, schema from the connected tool; `Listed` (the limit of 20 is the connector's, CON-17); `ReadOnly` only for the search and load tools of a catalog, else `Effect`; `Parallel`. Declared read-only, explicit approval, batch and draft reach TOOL-5 through the route's entry, not through `access`. | runs/tools/run-tool-gate.ts:157-211 |
| D5 | Names, descriptions and results of connected tools are outside text: using one taints the run. | runs/tools/run-tool-search.ts:31-36 |

### `prepare`: what will really run

| Id | Rule | TS |
|---|---|---|
| E1 | `resolve_call` of the registry with the route. An answer replaces name, arguments and route: from here on the **inner** tool is judged, recorded and run. Its name goes through D3; left out → `Refused("connector_name_conflict", "Connector tool name conflicts with a built-in tool")`. | Q:184-199 |
| E2 | The stored request keeps both: the wrapper's name and arguments and the resolved route (connector, resource, revision, connection, tool), in the form TOOL-5 T5-28 ports. A direct tool with a resource stores its route in the direct form. | Q:200-246 |
| E3 | A failure of resolving → the run is tainted and the model gets the cleaned error text; nothing is recorded. | Q:220-224 |

### The call

| Id | Rule | TS |
|---|---|---|
| F1 | Execution id for the connector = the effect key. Context: C6, plus the question function of TOOL-37 and the file reader F5. | T:50-62 |
| F2 | Answer = the last result event. No event → `{"error":"unknown tool <name>"}`. | T:50, 67-68, 101 |
| F3 | Error event → `{"error": <message>}` and the warning `connector.tool_failed` with tool name of the route, connector id, run, space. **Never the message** in the log: it can repeat a person's content. | T:80-91 |
| F4 | For each different text under a key `logId` or `log_id` anywhere in the result, and each id of an error: event `effect.recorded` `{tool, logId}`. | T:69-79, 92-100; providers/integration/composio/composio-errors.ts:29-50 |
| F5 | File reader: path resolved in the bot's workspace as TOOL-16 does, at most 50 MiB. No computer → `no computer is configured for this bot`. Too large → the text of TOOL-16. Else `<path> was not found on your computer or could not be read`. Type by name, unknown → `application/octet-stream`. | runs/tools/run-tools-files.ts:628-657 |
| F6 | An answer that may have been sent and got lost → `ToolError::Unknown` (CON-7 E4, CON-15 `Unknown`). It is never repeated. | mcp/mcp-connector.ts:1078-1142 |

### App card

| Id | Rule | TS |
|---|---|---|
| G1 | A result with an app posts a card above the reply. Apps are not fetched (`with_app` false) when the run is a background run or the worker has no file store. | T:53-55, 64-66 |
| G2 | HTML, with known secrets of the run taken out, is stored by `store_hidden`: name `<server> app.html`, type of `MCP_APP_MIME_TYPE`, group of the chat if it is one. | T:121-133; H:487-496 |
| G3 | `store_hidden`: SHA-256; a row of the same space, person, bot, group, private member, hash and type → its id, nothing new. Else file first, then one row (own family, version 1, name cut to the limit); row fails → file removed. Such files are never listed. | H:425-484 |
| G4 | Block: `{kind:"app", artifactId, server ≤200, tool ≤200, toolArguments, toolResult, csp?, prefersBorder?}`. `csp` only if it has `connectDomains` or `resourceDomains`. | T:134-149 |
| G5 | `toolResult`: `content` (else `[]`), `structuredContent`, `isError` (only true), `_meta`, if together at most 256,000 bytes of JSON; else only `structuredContent` with `content: []`; else `{content:[]}`. `toolArguments`: at most 64,000 bytes, else `{}`. Both with the run's secrets taken out. | mcp/mcp-app.ts:97-124; T:140-144 |
| G6 | Any failure here → warning `mcp_app.card_failed`; the call's result stays. | T:150-155 |

### Card for a lost MCP sign-in

| Id | Rule | TS |
|---|---|---|
| J1 | When discovery loses a server because only a person can renew its sign-in (CON-5 K9's error, looked for through at most 5 causes), and the run has a bot and was not stopped: the card. Best effort. | K:17-44 |
| J2 | Transaction: thread row `FOR UPDATE`; a message with nonce `mcp-reconnect:<server>:<run>` exists → none. | K:75-88 |
| J3 | Look at the last 50 messages, newest first. Skip those of runs of **another** person in this chat. The first `mcp_approval` block of this server: `connected` → post a new one; any other status → none. A message whose blocks cannot all be read → none. | K:89-111 |
| J4 | Block `{kind:"mcp_approval", name, serverId, transport, endpoint, needsOAuth:true, status:"pending"}`, message of the bot and run with that nonce, event `thread.message.created`, notice after commit. A transport that is neither `streamable_http`, `sse` nor `stdio` → none. | K:61-73, 112-139 |

### Search source (TOOL-4 `ToolSearchSource`, label `connected tools`)

| Id | Rule | TS |
|---|---|---|
| L1 | Catalogs = connectors whose search tool (route `__catalog_search`, no resource) this run was offered. None → the source answers None. | S:30-34 |
| L2 | `search`: each catalog at the same time, limit min(limit, 3), with schemas. `find`: load each id; CON-17 `UnknownTool` is no hit, not a failure. | S:17, 35-65, 78-88 |
| L3 | A catalog that fails → its hits are missing and the answer is marked incomplete. Hits: id, name, description, schema, next `UseTool`, detail `connectorId`. | S:66-77, 92-99 |

## Access

Person, space and bot come from the claimed run only. No argument of the model names an account outside C5's list: CON-10 R5 checks it at each call. A connection row of another person or another organization is never read.

## Transactions and order

- No transaction is open during discovery, `resolve_call`, a call or C2.
- A tool is judged on E1's result; nothing between judging and calling may change name, arguments or route.
- G2's file is written before the row; J2–J4 is one transaction.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant` with the run's person and space. Row security separates spaces, not people: every statement names `userId` too. Threads, messages, events and artifacts of private chats of other members are invisible.
- Organization connections are visible to members through the organization policy; the space still has to belong to that organization. Thread and run exist before the card; the artifact row needs the space and the bot.
- Restricted login test: an app card and a file result in a private and in a shared chat.

## Build steps

1. `run_connections.rs`: C1, C3 (pure), C4. 2. `context.rs`. 3. `runtime.rs` with the connectors that exist. 4. `source.rs` (`RunToolSource`) and D-rules. 5. `execute.rs` with `prepare`. 6. `search.rs`. 7. `hidden_artifacts.rs`, `app_card.rs`. 8. `reconnect_card.rs`, passed to CON-7 as a callback. 9. Tests with a fake connector.

## Acceptance tests

**Must exist before the run:** 1, 2, 4, 5, 6 and 8.

1. C1–C3: table of 12 rows (own, other person, other space, organization, guest, each status) → exact list and order.
2. C6: the owner takes an app off the list while the run works → the next call answers `The selected connected account is unavailable.` or has no account; the connector is not asked.
3. C4: a row revoked in between stays `revoked`.
4. D2: three kinds of run without a connected tool; D3: a tool called `write_file` from MCP is absent, from an installed source it has the prefix.
5. E1: the catalog's execute tool with a writing inner tool asks for approval of the **inner** one; the inner one is stored.
6. F6: an answer lost after sending → effect uncertain, one request at the server, also after a restart of the worker.
7. F3: an error with a text marker → the model sees it, the log does not.
8. G2, G5: a known secret in HTML, arguments and result is gone from the stored file and the card.
9. G5: results of 255,000 and 257,000 bytes, with and without `structuredContent`.
10. G3: the same app twice → one file; the file store down → result unchanged, one warning.
11. J2–J4: first outage one card; second run no card; after `connected` a new one; another person's open card does not count; two runs at once → one card each at most.
12. L2, L3: two catalogs, one fails → hits of the other, incomplete.
13. B3: after a cancelled run the session of an installed source is closed.

## Traps

- D3 with the offered names only would let a connected tool take the place of a built-in one that is off in this run.
- C6 uses the app's slug, not the connector id.
- E1 can change `ReadOnly`/`Effect`: the execute tool of a catalog is always an effect until resolved.
- J3: `dismissed` counts as answered: no new card.

## Open points

- A run of a connector that is added later (CON-20, 21, 13) needs no change here beyond its line in `runtime.rs`.
