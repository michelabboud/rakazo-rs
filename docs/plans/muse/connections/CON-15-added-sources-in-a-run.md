# CON-15 · Sources a person added (MCP, API, GraphQL): their tools and calls

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-27 (`sources::{settings, openapi, graphql_import}`), CON-1 (access, `allowed_install_ids`, secret rows), CON-3, CON-7 (`read_mcp_app`, rule G5), CON-17 |
| Grade | C — decides which tools a person's run may call and sends credentials |
| Size | about 1,000 new lines without tests |
| Files you may create or edit | `crates/adapters/src/sources/{installed,unavailable,api_call,graphql_call}.rs`, `crates/db/src/installed_sources.rs`, `crates/adapters/tests/pg_installed_sources.rs` |
| Shared lines | `crates/adapters/src/sources/mod.rs`: the four modules · `crates/db/src/lib.rs`: `pub mod installed_sources;` |

## Scope

`InstalledSources`: lists the tools of `capability_installs` of kind `mcp`, `api`, `graphql` for a person in a space and runs one call. A library for CON-18.

Not here: plugins (their servers are ordinary MCP servers, CON-7); adding a source (CON-26); turning a result into a tool answer, approval, waiting for an answer (CON-18).

## Today in Rust

Nothing uses `capability_installs`.

## Contract

```rust
pub struct SourceContext { pub space_id: String, pub user_id: String, pub run_id: Option<String>, pub operation_id: String, pub signal: AbortSignal, pub ask: Option<Arc<dyn AskPerson>> }
impl InstalledSources {
    pub async fn discover(&self, ctx) -> Result<Vec<ConnectedTool>, StorageError>;      // up to 20 as they are, else the three tools of CON-17 with prefix "installed", label "API"
    pub async fn resolve_call(&self, call, ctx) -> Option<(ResolvedCall, ConnectedTool)>;
    pub async fn execute(&self, call, ctx) -> SourceAnswer;                            // Result{data, app} | Error(text) | Unknown(text)
    pub fn end_run(&self, run_id: &str);  pub async fn close(&self);
}
```

`Unknown` = the request may have been sent and no answer came; used for calls that are not read-only.

## Behaviour

`N` = packages/adapters/src/integrations/installed-connectors.ts, `Q` = …/graphql-connectors.ts, `U` = …/installed-connector-unavailable.ts, `T` = …/installed-connectors.tool-definition.ts, `H` = …/connector-http.ts.

### Listing

| Id | Rule | TS |
|---|---|---|
| L1 | Rows: the person's own installs available in this space (CON-1 A1), kinds `mcp`, `api`, `graphql`, allowed by the Space policy as `capability:<id>`, oldest first. Organization installs of these kinds do not exist. | N:232-240 |
| L2 | Four sources at a time, the order of the rows stays. One source that fails never hides the others. | N:245-253, 324-329 |
| L3 | MCP: the stored config (CON-27 A7) and the credential give the headers; tools through CON-3 with questions allowed. The tool `resume` follows CON-7 G5. The tool's app address goes into the route. | N:265-286 |
| L4 | API: name = `name`, else `id`; description = `<METHOD> <path>`, and if there is a text that differs `<METHOD> <path>. Provider description: <first 500 characters>`; `read_only` only if the stored flag is set **and** the method is GET. | N:287-305, 1068-1072 |
| L5 | GraphQL: the same with `<query or mutation> <field>`; `read_only` only for a query. | N:306-323 |
| L6 | Route: connector `installed`, resource = install id, tool name = operation id (MCP: the server's name), group = CON-17 E5. | N:278-284, 298-303, 316-321 |
| L7 | A source that cannot be listed gives one stand-in: name `<slug>__unavailable`, slug = the name in lower case, other characters to `_`, at most 13, no `_` at the ends, else the kind; description word for word as T; reason cut to 400 characters + `...`, credential removed; tool name `UNAVAILABLE_TOOL` of CON-7; one warning. A cancelled run gives nothing and no warning. | T:1-35; U:12-25; N:324-329 |
| L8 | Names are made unique by CON-17 N1 over all sources; reserved are the names of all built-in tools of a run. The caller gives that list. | N:254 |

### One call

| Id | Rule | TS |
|---|---|---|
| X1 | `resolve_call`: without a route and a name that starts with `installed__` → by exact name among the tools of now; a route with `resourceId` → none; the route of the catalog's execute tool → by CON-17 L1/L4. | N:217-230 |
| X2 | The catalog's three tools are answered over the tools of now; execute runs the found tool by X3. | N:333-345 |
| X3 | Every call reads the install again with L1's conditions. No resource: `Installed connector route is missing`; not found: `Installed connector is unavailable`; the stand-in: `Installed source "<name>" could not list its tools on this turn, so none of them can be used yet. Tell the user it is temporarily unavailable and try again on a later turn.` | N:346-366; U:34-39 |
| X4 | Credential: the secret row named by the install, only if CON-1 A4 allows it; opened for this call, never kept. | N:453-462 |
| X5 | The operation must still be stored: `API operation is unavailable` / `GraphQL operation is unavailable`. | N:408-411, 428-431 |
| X6 | Result and error texts pass CON-3's redaction with the credential. | N:392-395, 421-424, 441-449 |
| X7 | MCP: one session per run and install (key `<space> <person> <run> <install>`), kept for the run; without a run one session per call. Long calls and questions as CON-3 T8, Q1–Q6; the asker's source name is the install's name. After a success `read_mcp_app` if the caller asked for the app. `end_run` closes the run's sessions. | N:169-200, 371-405 |

### API request

| Id | Rule | TS |
|---|---|---|
| P1 | `{name}` in the path: the argument percent-encoded like `encodeURIComponent`; missing → `Missing path parameter <name>`; `.` or `..` → `Invalid path parameter <name>`. Address = base path without its last `/` + `/` + path; query and fragment of the base are dropped. | N:1095-1106, 1213-1220 |
| P2 | Headers: `accept: application/json`, the stored ones, then header parameters that have a value; then the credential (CON-27 A4). | N:1107-1113, 1158 |
| P3 | GET, and DELETE without a declared body: every remaining argument goes into the query; null is left out; a list repeats the name, or is joined by `,` if declared so; an object is left out unless P5. | N:1114-1133 |
| P4 | Others: the declared query parameters go into the query; the body is the argument `body`; if the operation declares `body` and it is null, the JSON `null`; without `body` an object of the arguments not used so far. Content type = `bodyMediaType` or `application/json`. DELETE has a body only if the operation declares one and it was given. | N:1114-1119, 1134-1157 |
| P5 | Declared form objects: each field one parameter, null as empty text; with the comma form `name,value,…`; a nested value → `Query parameter <name> must be a flat object`. | N:1188-1211 |
| P6 | Through `guarded_http`, no redirect, 30 s, at most 1,000,000 bytes of answer, cut at a character. JSON if it parses, empty → null, else text. Answer `{status, data, truncated?}`; a status outside 2xx `{error: true, status, data, truncated?}` as a **result**. | N:1159-1182; H:105-128 |

### GraphQL request

| Id | Rule | TS |
|---|---|---|
| G1 | Document: `<type> <name>(<$var: Type, …>) { <field>(<var: $var, …>) { <selection> } }`, empty parts left out. Name = the id with characters outside `[A-Za-z0-9_]` as `_`, prefix `op_` if it does not start with a letter or `_`, cut to 80. | Q:289-299, 571-574 |
| G2 | Only arguments named in `variableTypes` are sent, and only those that were given; null is sent as null. | Q:301-304 |
| G3 | POST as CON-27 Q2, 30 s. Texts: `GraphQL request returned HTTP <n>`; over 2,000,000 bytes `GraphQL response exceeded the validation limit`; `… was not valid JSON`; `… was not a JSON object`; an `errors` that is no list or empty `GraphQL response contained invalid errors`; errors without data → the first message or `GraphQL operation failed`; no data object `GraphQL response contained no valid data`. | Q:306-348 |
| G4 | Answer `{status, data, errors?}`; a text over 1,000,000 bytes → `{status, data: <text cut at a character>, truncated: true, errors?}`. `errors`: the first 20, message ≤ 500, path ≤ 20 parts of ≤ 200. | Q:349-359, 580-614 |

## Access

The context's space and person decide, read from the run by the caller, never from a tool argument. Private addresses only with the deployment's setting, asked at each request.

## Transactions and order

Short reads; no transaction is open during a request. A request is sent once. Timeout or broken connection after sending: `Unknown` for tools that are not read-only, `Error` for read-only ones.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant` for the list of sources. `capability_installs` is bound to the person, not the space: the statement says in which space the source is available. A secret whose home is another space of the person is read in a `rakazo_db::system_tx`, by the id found in the tenant context.
- Restricted login test: a source that is available here and has its home in another space.

## Build steps

1. `installed_sources.rs` with the two reads. 2. `api_call.rs` and `graphql_call.rs` (request building as pure functions first). 3. `unavailable.rs`, `installed.rs`.

## Acceptance tests

Must exist before the run: 1–4.

1. Install of another person, of another space, not allowed by the policy, removed or forbidden between listing and call: not listed, and the call is refused before any request. (L1, X3)
2. A secret row of another person named by an install: no credential is sent. (X4)
3. A server that echoes the credential in header, body, number and error: never in the answer, the app or the log. (X6)
4. DELETE or POST cut after the request was read: `Unknown`, one request only. (order)
5. A stored `readOnly: true` on POST and on a mutation is not read-only. (L4, L5)
6. 20 and 21 tools; two sources with the same tool; a tool named like a built-in one. (L8, contract)
7. One broken MCP source among three; its stand-in and the call of it; a cancelled run. (L7, X3)
8. P1–P5 as tables of arguments → method, address, headers, body; take the cases of `installed-connectors.test.ts`.
9. 302 from the service, 500 with JSON, 1,000,001 bytes, text that is not JSON. (P6)
10. Each text of G3; partial data with 21 errors; 1,000,001 bytes. (G3, G4)
11. Two calls of one run use one MCP session; `end_run` closes it. (X7)

## Traps

- `URLSearchParams.set` replaces, `append` adds; the order of parameters follows the arguments. `serde_json::Map` sorts them: that is fine, only duplicates and lists matter.
- `String(value)` of a number in JavaScript has no `.0`: 5.0 is written `5`.
- A query argument named like the credential's parameter loses against the credential (set last).

## Open points

- None.
