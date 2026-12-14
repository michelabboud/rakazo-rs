# PAG-11 · Live values on a page: read and follow a source

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-3 (`access`), PAG-5 (`live_bindings`), PAG-9 (`with_app`), CON-7 and the package of connected apps (one connector that finds and runs a tool for a person), ACC-5 (stored approval rules) and TOOL-36 (their decision, `crates/core/src/approval_policy.rs`) |
| Grade | **C** (a page written by a bot runs a tool in the viewer's name) |
| Size | 2 procedures, 2 HTTP routes; about 650 new lines without tests |
| Files you may create or edit | create `crates/core/src/watch_refusal.rs` with unit tests, `bins/api/src/pages_pg/source.rs`, `bins/api/src/pages_pg/source_reader.rs`, `crates/db/src/pages/source.rs`, `bins/api/tests/pg_page_source.rs`; edit `crates/db/src/pages/mod.rs`, `bins/api/src/pages_pg/mod.rs`, `bins/api/src/pages_pg/app_routes.rs` (two routes) |
| Shared lines | `crates/core/src/lib.rs`: `pub mod watch_refusal;` · `pg_procedures.rs`: `pages/readSource`, `pages/followSource` |

**Before the run**, Ari or Opus writes cases 1 to 13. Deep review after the run.

## Scope

`/rpc/pages/{readSource, followSource}`; `POST /api/v1/page-app/source`, `POST /api/v1/page-app/source/follow`.

Not in it: checking a page's sources when it is saved (PAG-14); connecting apps; change triggers of routines, which use the same refusal rule.

## Today in Rust

Memory only (`rpc_pages2.rs`, search `read_source`). The rule decisions come from TOOL-36 (`crates/core/src/approval_policy.rs`). No plan has the port of `watchToolRefusal` (`packages/core/src/runs/action-approval.ts:170-193`): write it here over that decision, as `crates/core/src/watch_refusal.rs`, with `declaredRead` and `connectorToolApprovalIdentity` beside it. MEM-26 T3 needs the same function; if it is already in main, use it.

## Tables

`page_versions.source` (read only). `action_approval_rules` and `space_policies` through their own packages. Nothing is written and no value is stored or logged.

## Behaviour

`S` = `apps/api/src/content/page-source.ts`, `L` = `packages/contracts/src/artifacts/page-live.ts`, `R` = `apps/api/src/content/page-app-routes.ts`.

### The declaration

| Id | Rule | TS |
|---|---|---|
| B1 | Input `{pageId, version?, sourceId}`: version a whole number from 1, source id 1 to 64. Nothing else is accepted: the tool and its arguments are **never** taken from a request. | L 40-52; S 63-67 |
| B2 | The stored source of that version (default: current) is read under PAG-3 access: owner, or reviewer from `firstVersion`. | S 68-77 |
| B3 | `live_bindings` of that source, own key `sourceId`. No version, no such entry, no `live`, or a declaration that is not valid: none. | S 78-85 |
| B4 | No access counts as none here. A database error is an error, so that the client tries again. | S 293-305 |

### One reading

| Id | Rule | TS |
|---|---|---|
| R1 | Everything runs as the **viewer**: the viewer's apps, the rules of the viewer's present space, the viewer's approval rules. Never as the page's owner. | S 99-103 |
| R2 | More than 60 readings a minute per space, viewer and page: `rate_limited`. Counted before the declaration is read, joined readings included. | S 42, 216-217 |
| R3 | No declaration: `forbidden`. | S 218-219 |
| R4 | Equal readings at the same time (viewer, space, page, version as asked, source, SHA-256 of tool and arguments) share one run and its result. | S 220-234 |
| R5 | One limit of 20 s for R6 to R9. | S 39, 119 |
| R6 | The viewer has no connected app that this space allows: `not_connected`. | S 120-121; packages/adapters/src/integrations/connection-context.ts:68-86 |
| R7 | The tool list of the viewer; trouble → `failed`. The tool with exactly this name, else the connector's own lookup of the call (for tools outside the list); trouble → `failed`, nothing found → `not_connected`. | S 131-157 |
| R8 | The tool must say itself that it only reads: no explicit approval, not a batch tool, marked read-only. And the viewer's rules must decide neither "ask" nor "deny" for its name, its earlier names and its connector. Otherwise `forbidden`. **A missing mark is a refusal.** | S 158-173; packages/adapters/src/routines/routine-watch.ts:908-911; action-approval.ts:170-193 |
| R9 | Run with the declared arguments, `{}` when there are none. An error event, a thrown error, a result with `isError: true` or with an `error` that is not null: `failed`. | S 174-199 |
| R10 | No data → `null`. More than 262,144 bytes as compact JSON: `too_large`. | S 200-203; L 15 |
| R11 | Answer `{value, asOf}`, `asOf` = now. | S 204 |
| R12 | The log of a failure has page id, source id and the kind of error, never the value, the arguments or the tool's text. | S 149-153, 188-192 |

### Refusals (kind, message, code)

| Name | Kind | Message | Code |
|---|---|---|---|
| `not_connected` | `FORBIDDEN` | "Connect the app this page reads from to see live data." | `PAGE_SOURCE_NOT_CONNECTED` |
| `forbidden` | `FORBIDDEN` | "You can't read this source." | `PAGE_SOURCE_FORBIDDEN` |
| `too_large` | `UNPROCESSABLE_CONTENT` | "The data is too large to show live." | `PAGE_SOURCE_TOO_LARGE` |
| `rate_limited` | `TOO_MANY_REQUESTS` | "Refreshing too often. Try again soon." | `PAGE_SOURCE_RATE_LIMITED` |
| `failed` | `SERVICE_UNAVAILABLE` | "The live data could not be read." | `PAGE_SOURCE_FAILED` |

(S 46-61; L 72-84)

### Following

| Id | Rule | TS |
|---|---|---|
| F1 | Seconds = the declared `refreshSeconds`, at least 15, at most 86,400. No such value or no declaration: `forbidden`, before the stream starts. | S 307-320; L 18-24 |
| F2 | First event one interval after the start, then each interval: `{"type":"tick","everySeconds":n}`. Before each tick the declaration is read again; gone → the stream ends with `forbidden`. The interval stays the first one. | S 267-283 |
| F3 | Every 20 s without an event `{"type":"heartbeat"}`; the session check of PAG-10 E6 holds. | apps/api/src/routes/pages.ts (`followSource`); apps/api/src/routes/shared.ts:226-303 |
| F4 | No value and nothing about the viewer is in a tick. | S 259-266 |
| P1 | App routes: body at most 4,096 bytes, `{sourceId, version?}` strict; else 400 `{"error":"Invalid source"}`. | R 165-168, 190-193 |
| P2 | `POST /source`: a refusal is answered **200** `{"error":"<name>"}` from the table; every other known refusal → `"failed"`. | R 169-181; L 86-88 |
| P3 | `POST /source/follow`: F1 refusals are normal errors; then `text/event-stream; charset=utf-8`, `data: <json>\n\n` per event, `no-store`, `no-referrer`. | R 194-220 |

The same reader object serves RPC and app routes, so R2 and R4 count both together.

## Access

| | Own apps | Page |
|---|---|---|
| Owner | the owner's | all versions |
| Reviewer | **the reviewer's**, in the reviewer's present space | from `firstVersion` |
| Others, shared link | none | 404 through B4 → `forbidden` |

## Transactions and order

The declaration is one short read transaction. No transaction or connection is held while the tool runs or between ticks.

## Build steps

1. `crates/db/src/pages/source.rs`: `stored_source(tx, caller, page_id, version) -> Option<String>`.
2. `source_reader.rs`: `trait SourceTools { tools(viewer), resolve(call), run(call, deadline) }` so that the tests need no connector; `SourceReader` with the counter and a map of running reads (`tokio::sync::watch` or a shared future). A dropped caller must not cancel the others.
3. `source.rs`: procedures and follow stream; then the two app routes.

## Acceptance tests

1. Owner reads a value; `restart()`; again. (R11)
2. A reviewer reads with **their** app and their space's rules: the fake connector sees the reviewer's ids. (R1)
3. Each refusal with kind, text and code. (R2-R10)
4. A tool without the read-only mark, a batch tool, a tool with explicit approval, a rule "ask", a rule "deny" under the tool's earlier name: `forbidden`, the tool did not run. (R8)
5. A request with extra keys `tool` or `args`: refused as invalid, nothing runs. (B1)
6. Page saved again with another tool: the next reading uses the new one; asking for the old version uses the old one. (B2)
7. Reviewer below `firstVersion`, access revoked, visibility back to private: `forbidden`. (B2, B4)
8. Ten equal readings at once: one run. One caller leaves: the others still get the value. (R4)
9. 61 readings in a minute over RPC and app together. (R2)
10. A tool that hangs: `failed` after the limit (short in the test), its task is stopped. (R5)
11. Value of exactly 262,144 bytes and one more; non-ASCII text. (R10)
12. Follow: clamping at 1, 15, 100,000 seconds; a tick; access revoked → end; a heartbeat; database error at a tick → error, not `forbidden`. (F1-F4, B4)
13. App routes: 200 with the error name, 400, stream format, removal of the app ends the stream. (P1-P3)
14. The log of a failed reading contains no argument and no value. (R12)

## Traps

- `sourceId` can be `constructor` or `__proto__`: a Rust map has no such keys, keep it that way and test one.
- The size is that of the compact JSON text, not of the Rust value.
- `version` absent and `version` = current are two different keys in R4.

## Open points

- The names of the connector trait come from CON-7, of the rule reader from ACC-5 (`crates/db/src/approval_settings.rs`). Wire them in step 2; if they differ from what is written here, the behaviour table wins.
