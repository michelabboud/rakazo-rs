# MEM-28 · Events of MCP servers: list, describe, poll

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1 (which servers a bot may use), CON-3 (guarded requests, redaction), CON-5 (OAuth tokens); MEM-20 uses it |
| Grade | **C**: uses a person's server credentials. The tests marked † must exist before the implementation. |
| Size | 2 procedures, 1 client; about 1,000 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/mcp/events/{mod,protocol,headers,catalog}.rs`, `crates/db/src/mcp_event_access.rs`, `bins/api/src/routines_pg/mcp_events.rs`, `bins/worker/src/watches/mcp_source.rs`, `bins/api/tests/pg_mcp_events.rs`; edit `bins/worker/src/watches/mod.rs` (port), `bins/api/src/rpc_rrsm.rs` (two dispatch arms) |
| Shared lines | `crates/adapters/src/mcp/mod.rs`: `pub mod events;`; `crates/db/src/lib.rs`: one module line |

## Scope

`routines.mcpEventServers`, `routines.mcpEventTypes`; library `McpEvents::{servers, types, schema, validate, poll}` and `still_authorized`. Users: MEM-20 (poll, validate), MEM-25 (`schedule_events`), MEM-23 and MEM-33 (validate).

## Today in Rust

`bins/api/src/rpc_routines2.rs` answers both procedures from sample data. CON-3's client speaks the normal protocol with a session; events use single requests without one, so only `guarded_http`, the SSE line parser and `redaction` are reused.

## Tables

Read: `mcp_servers`, `bot_mcp_servers`, `member`, `space_members`, `bots`, `spaces`, `space_policies`, `secrets`.

## Behaviour

EC = `/home/michel/projects/rakazo/packages/adapters/src/mcp/events/event-client.ts`, EP = `event-protocol.ts`, EH = `event-headers.ts` beside it.

### Access and answers

| Id | Rule | TS |
|---|---|---|
| A1 | Bot in the space, not archived, space not being deleted, person a member. | EC 65-75 |
| A2 | Server: transport `streamable_http`, usable by this person for this bot (CON-1), and either for all bots or assigned to this bot, space and person. | EC 54-63 |
| A3 | `mcpEventServers`: bot readable (else its 404), then `{id, name}` by name, id. No client configured: `[]`. | EC 146-153; `apps/api/src/routes/routines.ts:167-170` |
| A4 | `mcpEventTypes`: per type `name, title, argumentNames, requiredArguments, argumentFields, acceptsArguments`; the first 20 properties as fields; a property with choices that is not a text is left out. Everything redacted, then checked against the contract: `The MCP event catalog could not be read.` | EC 97-124, 155-178 |
| A5 | Errors of the procedure: may be tried again → `SERVICE_UNAVAILABLE` `Could not read MCP events. Try again.`; else `BAD_REQUEST` with the client's text. Anything else is an internal error. | `apps/api/src/routes/routines.ts:85-94` |
| A6 | `schema(server, name)`: the redacted input schema, or `This MCP event does not support polling.` | EC 180-187 |
| A7 | `validate` = a poll without a cursor. | EC 189-193 |

### One request

| Id | Rule | TS |
|---|---|---|
| P1 | `POST` JSON-RPC, id 1, protocol `2026-07-28`, extension name, headers and `_meta` exactly as cited. `mcp-name` and argument headers encoded by H2. | EP 12-13, 121-144 |
| P2 | All requests of one call share 20 s. | EC 50, 300 |
| P3 | Stored headers are sent except `accept`, `content-type`, `mcp-protocol-version`, `mcp-method`, `mcp-name` and all `mcp-param-*`. A stored secret becomes `Authorization: Bearer …` (not doubled). | EC 326-338 |
| P4 | OAuth only when no authorization header is stored: a token that is not expired, else sign-in needed. A 401: replace the token once and send again. | EC 321-325, 355-372 |
| P5 | Answer: JSON or an event stream, at most 256 KiB; in a stream the first message with id 1 counts. | EP 77-106 |
| P6 | Status and error codes to texts in the order of the cited lines: 408, 429, 5xx → retry `The MCP server is temporarily unavailable.`; 401, 403 and -32024 → `Check the MCP server connection and event access.`; -32025 → retry `The MCP server has reached its event limit.`; -32602 → `The MCP server rejected these event arguments.`; -32023, -32026 → `This MCP event is no longer available.`; else `The MCP server returned an invalid event response.` | EP 145-209 |
| P7 | `server/discover` first. Not supported (-32601, -32022, or 400 or 404 without a code or JSON) → no events, not an error. | EP 115-119, 160-189; EC 78 |
| P8 | Other errors to texts: cited lines. Redirect `Configure the final MCP server URL to receive events.`; refused address `This MCP server cannot be reached.`; too large `MCP event response is too large.`; connection failure → retry `Could not read MCP events.`; sign-in needed, wrong server, OAuth error, secret that cannot be opened → `Reconnect the MCP server to receive events.`; secret row gone → retry `The MCP server connection changed. Try again.` | EC 301-320, 375-406 |

### Catalogue, headers, polling

| Id | Rule | TS |
|---|---|---|
| E1 | Pages of at most 200 types, at most 10 pages: `The MCP server returned too many event pages.`; a page not in the form: `The MCP server returned an invalid event list.` Only types that can be polled and whose headers H1 accepts. | EC 77-95; EP 23-40 |
| H1 | `x-mcp-header` in an input schema: allowed only on a property reached through `properties`; types integer, string, boolean; no duplicates; at most 32 headers, 4 KiB a line, 8 KiB together, depth 64. Anything else: the type is not offered. | EH 3-100 |
| H2 | A value with leading or trailing space, characters outside printable ASCII, or of the form `=?base64?…?=` → `=?base64?<base64>?=`. | EH 102-108 |
| H3 | Argument headers from the saved arguments; wrong type or too long: `Check the MCP event arguments.` A required argument missing: `Fill in the required MCP event arguments.` | EH 110-137; EC 283-293 |
| L1 | `poll(scope, event, previous)`: cursor only when the revision is the same; `maxEvents` 10, `maxAgeMs` 2 days. An event with another name, or a wrong form: `The MCP server returned an invalid event batch.` | EC 195-216; EP 41-57 |
| L2 | Answer: revision, cursor, `truncated` only when a cursor was sent, next poll 0 when there is more, else at most 1 day, events with the data redacted and as JSON text. Ids and cursor stay as received. | EC 217-231 |

### Still allowed

| Id | Rule | TS |
|---|---|---|
| S1 | Inside the caller's transaction, `FOR SHARE` in this order: server with this revision; assignment unless for all bots; organization membership if the server belongs to one; then A1 and A2 again. Any miss: false. | EC 233-270 |

## Access

A1, A2 before every request. A server's credentials go only to its own address.

## Transactions and order

No transaction during a request. S1 runs in MEM-19's transaction.

## Build steps

1. `headers.rs`, `catalog.rs`: pure. 2. `protocol.rs` against a local test server. 3. `mcp_event_access.rs`. 4. Client. 5. Procedures and port.

## Acceptance tests

1. † A bot without assignment, a server of an organization the person left, an archived bot: not offered and not polled. 2. † Stored header `mcp-method` or `mcp-param-x` is not sent. 3. † A secret in title, description, schema and data is masked; a cursor that contains it is returned unchanged and never shown. 4. † Assignment removed between poll and run: no run. 5. 401, then a new token, then 200; 401 twice. 6. Each line of P6 and P8. 7. Server without events: `[]`. 8. 11 pages; a repeated cursor. 9. Cases of `event-headers.test.ts`. 10. Answer as stream with a ping, another id, then id 1; 256 KiB + 1. 11. New revision: polled without a cursor. 12. `nextPollMs` 10 days → 1 day.

## Traps

- `required` may name arguments that are not in `properties`.
- Number checks use the safe integer range of JavaScript.

## Open points

None.
