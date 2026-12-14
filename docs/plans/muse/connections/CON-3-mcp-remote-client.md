# CON-3 · MCP client for remote servers (library, no procedure)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-P0 (README: path dependencies of `rakazo-adapters`), TOOL-1 (`rakazo_core::secret_values`) |
| Grade | B |
| Size | about 1,450 new lines without tests |
| Files you may create or edit | `crates/adapters/src/mcp/mod.rs`, `crates/adapters/src/mcp/{guarded_http,json_rpc,streamable_http,legacy_sse,session,session_cache,elicitation,call_clock,output_schema,result}.rs`, `crates/adapters/src/mcp/redaction.rs`, `crates/adapters/src/mcp/tests/*.rs`; in `crates/adapters/src/safe_http.rs` only visibility: `PinnedDns`, `is_public`, `is_blocked_hostname` and the fields of `PinnedDns` become `pub(crate)` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod mcp;` |

## Scope

The client half of the Model Context Protocol over HTTP, written by hand on `reqwest`: address checks, one HTTP request, Streamable HTTP, the old HTTP+SSE form, a session with `initialize` / `tools/list` / `tools/call` / `resources/read`, server questions (elicitation), time limits, size limits, result clean-up, secret redaction. Everything is a library with tests against a local server; nothing is called from a handler yet.

Not here: starting local processes (CON-4), OAuth (CON-5; this package only defines the `AuthProvider` trait), which servers a bot may use and health (CON-7), the cards and the run (CON-18).

There is no MCP crate in the workspace and none may be added. TS uses `@modelcontextprotocol/sdk` 1.32.2. The SDK is not in the TS checkout, so its wire behaviour is written out below; where a row says "SDK" there is no TS line to open.

## Today in Rust

- `crates/adapters/src/connectors.rs` has constants and pure helpers only: `McpLimits`, `mcp_tool_name`, `unavailable_tool`, `MCP_TIMEOUT_MS`, `MCP_TOOL_TIMEOUT_MS`. Use them, do not copy them. It has no transport.
- `crates/adapters/src/safe_http.rs` resolves once, pins the checked addresses and refuses redirects, but it buffers the whole body, drops response headers and takes HTTPS only. Reuse `PinnedDns` and `is_public`; build the streaming variant in `guarded_http.rs`.
- `crates/adapters/src/types.rs`: `AbortSignal` is a flag that must be polled. Public functions here take `&AbortSignal` and poll it every 100 ms in a `tokio::select!` arm; dropping the future must also end the work.
- `rakazo_core::secret_values` (TOOL-1) replaces known values. Use it for R1, do not write a second one. No regex crate is available: the `Bearer` and trigger-token scans of R2 are written by hand.

## Behaviour

### Addresses and one request

| Id | Rule | TS |
|---|---|---|
| A1 | Checks in this order, each with its message: unparsable → `Connector URL is invalid`; scheme not http/https → `Connector URL must use HTTPS`; user or password → `Connector URL must not contain credentials`; fragment → `Connector URL must not contain a fragment`; metadata host → `Connector URL targets a private host`. | adapters/src/mcp/remote-mcp.ts:605-618 |
| A2 | Without `allow_private_endpoint`: any `http:` URL → `Connector URL must use HTTPS`; a private host → `Connector URL targets a private host`. When the setting would surely lift the refusal (a literal address that is not link-local/metadata, or `http` to localhost/loopback) the text continues `. Set MCP_ALLOW_PRIVATE_ENDPOINT=true on the API and worker to allow it.`; for the HTTPS message the same sentence follows after one full stop. | remote-mcp.ts:620-644 |
| A3 | "Private host" = `localhost`, `*.localhost`, `*.local`, `*.internal` (one trailing dot removed) or a literal non-public address. | remote-mcp.ts:889-896, contracts/src/clients/network-host.ts:213-221 |
| A4 | `http` to localhost/loopback with the setting on: accepted without DNS. Otherwise resolve; every answer must pass: setting off → non-empty and all public; setting on → non-empty, none link-local or metadata, and not a mix of private and public. Refusal: `Connector URL resolves to a private address`. After that, `http` with any public answer → `Connector URL must use HTTPS`. | remote-mcp.ts:645-657, 904-943 |
| A5 | The address classes are those of `network-host.ts:30-137`. Documentation ranges count as public there, `safe_http::is_public` refuses them: keep the stricter Rust answer and list it in the report. | network-host.ts:27-43 |
| A6 | The connection goes to the addresses that were just checked (pin), host name kept for TLS. | remote-mcp.ts:681-706 |
| A7 | Status 300–399 → body released, error `Connector redirects are not allowed` (`ConnectorRedirect`). Through a session the text is `MCP redirects are not permitted; configure the final HTTPS URL explicitly`. | remote-mcp.ts:710-713, adapters/src/mcp/mcp-transport.ts:283-286 |
| A8 | A failure to connect reads `Could not reach <host[:port]>: <reason>`, without the reason part when none is known. Failures that prove no connection was made (DNS, connect, certificate) are `NeverConnected`; every other one is `MayHaveBeenSent`. Callers use this difference: anything unclear counts as sent. | remote-mcp.ts:790-862 |
| A9 | A refused address is a security event `egress.refused` with `host` (253 characters at most) and the message. Offer a callback `on_refused(host, reason)`; CON-7 connects it. | adapters/src/network/network-address.ts:111-119 |

### Session URL and headers

| Id | Rule | TS |
|---|---|---|
| H1 | Session URL limits: at most 2,048 characters (`MCP URL exceeds 2048 characters`), no user, password or fragment (`MCP URL must not contain credentials or a fragment`), HTTPS unless loopback `http` with `allow_http_localhost`, or any `http` with `allow_private_endpoint` (`MCP remote URL must use HTTPS`). Authorization URLs have their own limit of 8,192, exported as `MAX_AUTHORIZATION_URL_LENGTH`. | mcp-transport.ts:147-177 |
| H2 | Only these request headers go out: `accept`, `content-type`, `authorization`, `user-agent`, the configured ones, and on the endpoint's own origin also `mcp-session-id`, `mcp-protocol-version`, `mcp-method`, `mcp-name`, `last-event-id` and `mcp-param-*`. | mcp-transport.ts:139-146, 196-205, 244-251 |
| H3 | To another origin: session headers are left out, and so is every header whose value equals a configured header's value. | mcp-transport.ts:245-249 |
| H4 | Configured headers are set last on the endpoint's own origin, so they win over the bearer of the auth provider. | mcp-transport.ts:258-260 |
| H5 | To a local `http` address, `authorization`, `cookie`, `proxy-authorization` and configured headers are dropped unless `allow_local_http_credentials`. | mcp-transport.ts:252-257 |
| H6 | GET and HEAD to an origin other than the endpoint's get 4 s; if that fails, the same path and query is tried once on the endpoint's origin without `authorization`, `cookie`, `proxy-authorization`. Other methods are never repeated. A cancelled call does not fall back. | mcp-transport.ts:302-335 |
| H7 | Response bodies: 16 MiB. A declared length above it fails before reading. A successful event stream that the request asked for is limited per event (an empty line ends an event; CRLF counts two bytes), everything else as a whole. Message `MCP server response exceeds 16 MB`. | adapters/src/mcp/mcp-response-limit.ts:4-89 |

### Protocol (SDK 1.32)

| Id | Rule | Source |
|---|---|---|
| P1 | `initialize` with `protocolVersion` `2025-11-25`, `clientInfo` `{name, version}` (session `rakazo-<slug>` / `0.1.0`; plain client `rakazo` / `0.1.0`) and capabilities `{extensions:{"io.modelcontextprotocol/ui":{mimeTypes:["text/html;profile=mcp-app"]}}}`, plus `elicitation:{form:{}}` when questions are allowed. | mcp-transport.ts:431-437, mcp-elicitation.ts:29-30, 533-546, mcp-app.ts:12-15 |
| P2 | Accepted answer versions: `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`, `2024-10-07`; another one → `Server's protocol version is not supported: <v>` and the connection is closed. Then `notifications/initialized`; after it every request carries `mcp-protocol-version`. | SDK |
| P3 | Each message is one POST with `accept: application/json, text/event-stream`. A `mcp-session-id` response header is kept and sent from then on. 202 → nothing to read. `application/json` → one message or an array. `text/event-stream` → events of type `message` or none; `id:` and `retry:` are remembered. Another content type → error code −1 `Streamable HTTP error: Unexpected content type: <type>`. | SDK |
| P4 | A status outside 2xx → `Streamable HTTP error: Error POSTing to endpoint: <body text>` with the status as code. | SDK |
| P5 | After `initialized` is accepted with 202, open the GET stream for server messages; 405 means the server has none and is fine. A broken GET stream, or a POST stream that had an event id but no response yet, is reopened with `last-event-id`, at most 2 times, after 1 s then 1.5 s, or the server's `retry`. | SDK |
| P6 | 401 with an auth provider: read `resource_metadata` and `scope` from `WWW-Authenticate`, ask the provider once for new credentials and send the message again; a second 401 → `Streamable HTTP error: Server returned 401 after successful authentication`. 403 with `error="insufficient_scope"` is handled once per distinct header the same way. | SDK |
| P7 | Closing: DELETE with the session id, at most 5 s, 405 is fine, then drop everything open. Closing never fails and never waits longer than 5 s per step. | remote-mcp.ts:316-317, 572-583, mcp-close.ts:2-19 |
| P8 | Requested `sse` that answers the first GET with 405 is retried once as Streamable HTTP with a fresh session. `streamable-http` falls back to `sse` only when both `allow_legacy_sse` and `fallback_to_sse` are set. Connect budget 15 s in all. | mcp-transport.ts:446-526 |
| P9 | Old SSE form: GET the endpoint; the `endpoint` event names the POST address, which must have the same origin; answers arrive on the GET stream. | SDK |
| P10 | Every server-to-client request other than `elicitation/create` and `ping` is answered with error −32601 `Method not found`; `ping` with `{}`. | SDK |

### Tools

| Id | Rule | TS |
|---|---|---|
| T1 | `tools/list` follows `nextCursor` for at most `MCP_MAX_PAGES` (20) pages and `MCP_MAX_TOOLS` (250) tools; tools whose `_meta.ui.visibility` is an array without `model` are skipped and do not count. The shortest `ttlMs` of all pages is kept, negative as 0. | remote-mcp.ts:163-190, mcp-app.ts:24-28 |
| T2 | A session keeps its list until `ttlMs` has passed (for its whole life without one) or `notifications/tools/list_changed` arrives; a listing that was already running when that arrived is not kept. `refresh` skips the kept list. A kept answer says `cached`. | mcp-transport.ts:418-422, 555-577 |
| T3 | A call result is reduced to `content` (an array, else `[]`), `structuredContent`, `isError`, `_meta`; nothing else a server sends survives. | mcp-transport.ts:593-600 |
| T4 | Without error, a text block that is the JSON of `structuredContent` is dropped, unless its JSON holds a number that a double cannot hold exactly. Error results keep every block. | adapters/src/mcp/mcp-structured-text.ts:10-90 |
| T5 | `limit_remote_mcp_payload`: 1,000,000 bytes of JSON; valid still PNG/JPEG parts do not count; past it `{truncated:true, content:"<first 1,000,000 bytes, cut at a character>"}` with picture data replaced by the not-attached note. | adapters/src/mcp/mcp-result-limit.ts:4-22, mcp-result-images.ts:28-70 |
| T6 | A tool with an `outputSchema`: no `structuredContent` and no error → error −32600 `Tool <name> has an output schema but did not return structured content`; a mismatch → −32602 `Structured content does not match the tool's output schema: <reason>`. A schema that cannot be understood never hides the tool: its output is accepted and one warning is logged (reason at most 300 characters). | mcp-output-schema.ts:28-107, SDK |
| T7 | `resources/read` waits 10 s. | mcp-transport.ts:603-612, contracts/src/integrations/mcp-app.ts:16 |
| T8 | Requests without another limit: 30 s. Long tool calls: 6 min without progress, 15 min in all, plus at most 15 min of answering time; progress restarts only the 6 minutes. Time while a question is open counts for neither, but a wall-clock ceiling of total + 15 min ends the call in every case. Text `MCP error -32001: Request timed out`. | remote-mcp.ts:54-68, mcp-elicitation.ts:206-304 |
| T9 | Progress is only reported when the call carries `_meta.progressToken`; send it on every long call. When a call ends early, send `notifications/cancelled` with its request id. | mcp-elicitation.ts:472-477, SDK |

### Questions from the server

| Id | Rule | TS |
|---|---|---|
| Q1 | Only form mode. URL mode, more than 10 fields, a required name without a field, a name outside 1–64 characters, a nested or multi-select field, an empty or > 25 options list, an impossible range → answer `decline`, shown to nobody. | mcp-elicitation.ts:53-80, 176-204 |
| Q2 | Field mapping, defaults and bounds exactly as `questionField` (text ≤ 2,000, label ≤ 120, description ≤ 300, message ≤ 1,000, source ≤ 200 on one line; a default the field would refuse is left out; formats email, uri, date, date-time). | mcp-elicitation.ts:34-40, 82-174 |
| Q3 | A question goes to the calls in flight: all from one run → that run; several runs and the question arrived on the response stream of one of them → that one; otherwise `decline`. Nobody to ask → `decline`. A second question of a run while one is open → `decline`. Each decline is logged with one of `calls_from_several_runs`, `nobody_to_ask`, `unsupported_form`, `question_already_open`. | mcp-elicitation.ts:348-389 |
| Q4 | While a question is open the clocks of the run's calls are paused; it is closed when all of them have ended. A failed ask is `cancel`. | mcp-elicitation.ts:369-387 |
| Q5 | With questions allowed, every `tools/list` and `tools/call` carries `_meta["io.modelcontextprotocol/clientCapabilities"]`. | mcp-elicitation.ts:402-412, 466-467 |
| Q6 | A result with `resultType: "input_required"`: answer its `inputRequests` one after another and send the call again with `inputResponses` under the same keys and the returned `requestState`; at most 4 sends. Ends as an error result with one of: `The server asked for input, but this connection does not take questions.` · `The server kept asking for input and never finished the call.` · `The server asked for input this client cannot give.` | mcp-elicitation.ts:414-531 |

### Run-scoped session cache

| Id | Rule | TS |
|---|---|---|
| C1 | One session per key (scope, endpoint, private setting, questions allowed, SHA-256 of the headers' JSON); concurrent first calls share one connect. | remote-mcp.ts:449-472, 559-570 |
| C2 | The server no longer knows the session (404, or 400 whose text matches `Bad Request: Server not initialized`, `No valid session ID…`, `Mcp-Session-Id header is required`) → one replay on a fresh session. | remote-mcp.ts:376-383, 945-956 |
| C3 | A broken connection or a timeout drops the session from reuse; calls still running on it finish, the last one closes it. | remote-mcp.ts:384-401, 537-547 |
| C4 | Idle sessions close after 10 min; `end_run(run_id)` closes a run's sessions; `close()` closes all. | remote-mcp.ts:313-315, 405-447 |

### Redaction

| Id | Rule | TS |
|---|---|---|
| R1 | The shared function of TOOL-1 (T1-23) replaces every covered stretch with `[redacted]`. Overlapping matches form one stretch, touching ones stay separate. A value with line breaks also protects each of its lines of ≥ 16 characters without white space. Empty values are ignored. | core/src/messages/events.ts:682-747, core/src/messages/secret-matcher.ts:108-148 |
| R2 | `sanitize_connector_error`: the message, or for an empty one the inner error's, else `<name> <code>` or `<name> without a message`; `Bearer …` → `Bearer [redacted]`; `trg_live_…`/`trg_test_…` → `[redacted]`; then R1; first 2,000 characters. | adapters/src/integrations/connector-safety.ts:20-43 |
| R3 | `redact_connector_payload` applies R1 to every string and every key; a number or boolean whose text is a secret becomes `"[redacted]"`. | connector-safety.ts:45-68 |

## Transactions and order

No database. A request that may have been sent is never repeated, except C2 (the server says it did not run it) and P6 (the server refused it).

## Build steps

1. `redaction.rs`: `sanitize_connector_error` and `redact_connector_payload` on top of the shared function.
2. `guarded_http.rs`: `pub struct EndpointPolicy { pub allow_private_endpoint: bool }`, `pub async fn inspect_remote_url(raw, policy, resolver) -> Result<Checked, EndpointError>`, `pub async fn send(checked, GuardedRequest) -> Result<GuardedResponse, TransportError>` where `GuardedResponse { status, headers, body: BoxStream<Result<Bytes, TransportError>> }` is already size-limited. `trait` for the resolver stays `safe_http::ResolveHostname`.
3. `json_rpc.rs`: message types, id counter, pending map, dispatch of notifications and server requests.
4. `streamable_http.rs` and `legacy_sse.rs` behind `trait Transport { async fn send(..); async fn close(..); fn session_id(..) }`; an SSE line parser with unit tests for split chunks and CR, LF, CRLF.
5. `call_clock.rs`, `elicitation.rs` (types `ToolQuestion`, `ToolQuestionField`, `ToolQuestionAnswer` with the JSON of `contracts/src/…/tool-question.ts`, plus `check_tool_question_values` from lines 83-145 of that file).
6. `output_schema.rs`: a small validator for `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `const`, `anyOf`, `oneOf`, `allOf`, `minimum`, `maximum`, `minLength`, `maxLength`, `minItems`, `maxItems`, local `$ref`. Any other keyword is ignored, `pattern` and `format` included.
7. `session.rs`: `McpSession::{connect_remote, list_tools, call_tool, read_resource, is_open, close}` and `trait AuthProvider { async fn access_token(&self) -> …; async fn reauthorize(&self, Challenge) -> …; }`. Leave `connect_transport(Box<dyn Transport>)` public inside the crate for CON-4.
8. `session_cache.rs`, `result.rs` (T3–T5, R2, R3 wrappers).

Check after each step: the unit tests of that file.

## Acceptance tests

`crates/adapters/src/mcp/tests/`, against a TCP server in the test that speaks the cases below; the test connection uses loopback `http` with the private setting on.

1. Connect, list two pages, call, close: the server saw `initialize`, `initialized`, the session id and the version header on every later request, and a DELETE. (P1–P3, P7, T1)
2. The same with answers as JSON and as an event stream cut in the middle of a line. (P3)
3. Each message of A1, A2 and A4 for one URL each, with the setting on and off; DNS is not asked for A1 and A2. (A1–A4)
4. A name that resolves to a public and a private address is refused with the setting on; the same name resolving differently the second time still connects to the first, checked address. (A4, A6)
5. 302 is refused, the target is never contacted. (A7)
6. Refused port → `NeverConnected`; connection cut after the request was read → `MayHaveBeenSent`. (A8)
7. Header rules: configured header to own origin, nothing configured to another origin, not even under another name; nothing to loopback without the credentials flag. (H2–H5)
8. Body of 16 MiB + 1 as JSON fails; a stream of many small events that is larger in sum does not. (H7)
9. An unknown protocol version ends the connect with the exact text. (P2)
10. 401 once → provider asked once, the message repeated once; 401 twice → exact error. (P6)
11. `sse` endpoint answering 405 connects as Streamable HTTP. (P8)
12. `list_changed` during a running listing: the next `list_tools` asks again. (T2)
13. Result with an extra top-level key loses it; duplicate text is dropped; with `9007199254740993` in it, it stays; an error result stays whole. (T3, T4)
14. 1,000,001 bytes are truncated at a character border; a result whose size is only a valid PNG is not. (T5)
15. Output schema: missing structured content, wrong type, an unknown keyword, a schema that is not an object. (T6)
16. Paused clock: with test time, a call waits 10 min on a question and still has its full 6 min afterwards; the ceiling ends it even while a question is open. (T8, Q4)
17. Every refusal of Q1, one accepted form of each field type with bounds, one decline per reason of Q3, two runs on one session where the question arrives on one response stream. (Q1–Q3)
18. `input_required` twice, then a result; four times → exact text; an unknown kind of request → exact text. (Q6)
19. Session cache: two first calls connect once; 404 replays once and not twice; a timed-out call does not cut off a parallel one; idle and `end_run`. (C1–C4)
20. Redaction: overlapping, touching, multi-line key printed as one line, empty value, value longer than the text. (R1–R3)

## Traps

- The GET stream and a POST stream can both deliver messages; a response may arrive on either. Match by id only.
- Do not use `reqwest`'s global timeout for streams: it would end a healthy long call.
- A response limit for the whole stream would end healthy sessions; H7 counts per event.
- `Retry` of `reqwest` must stay off, as in `safe_http::send`.

## Open points

- T6: TS uses a full JSON Schema validator. The subset accepts more than TS. Accepted on purpose; say so in the report.
- Local `http` in TS uses a fetch without DNS checks only for the exact configured origin (mcp-transport.ts:187-195); keep that condition.
