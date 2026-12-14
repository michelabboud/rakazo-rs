# CON-24 · Looking at connections: list, app directory, rename, an app's tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-11, CON-17, CON-10 |
| Grade | B |
| Size | about 700 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/{directory,reconcile,health}.rs`, `crates/db/src/connections.rs`, `bins/api/src/rpc_connections_pg.rs`, `bins/api/tests/pg_connection_lists.rs` |
| Shared lines | `pg_procedures.rs`: `connections/list`, `connections/catalog`, `connections/rename`, `connections/tools` |

## Scope

Four procedures, the matching of rows with what the provider reports, and the check whether shared accounts still work.

## Today in Rust

Samples in `bins/api/src/rpc_mcp2.rs` (2526-2562). The sign-in flows are CON-11, removal is CON-12.

## Behaviour

`R` = apps/api/src/routes/connections.ts, `S` = packages/adapters/src/providers/integration/composio/composio-connection-state.ts.

### List

| Id | Rule | TS |
|---|---|---|
| L1 | Own rows of this Space and all rows of its organization, in every state, also `revoked`. Read the organization id first, then the rows (both sides of the OR by index). | R:266-269; packages/db/src/spaces/organization-items.ts:52-80 |
| L2 | DTO: `id, connectorId, provider, displayName, status, capabilities: [], createdAt`; for shared rows also `organization: true` and `manageable` = caller is owner or admin. | apps/api/src/integrations/connection-ownership.ts:11-24 |
| L3 | Shared `connected` rows with an own ref are checked per connector (H1); an unhealthy one is shown as `error`, the row is not changed. | R:273-306 |
| L4 | `chatApp: true` for a shared row whose app is an available chat app. | R:307-310 |

### Health of shared accounts

| Id | Rule | TS |
|---|---|---|
| H1 | Key `[organization, connector, sorted "<id>:<updatedAt ms>"]`. A result is kept 30 s, also a failed one; callers at the same time share one request. At most 1,000 entries, oldest first out. 4 s for the request; failure or time-out → rows as stored. | R:175-208 |
| H2 | The check itself: `load_reconnect_check` of CON-11 O4. | packages/adapters/src/integrations/connection-context.ts:112-124 |

### Directory

| Id | Rule | TS |
|---|---|---|
| D1 | `connectorId` → that connector, unknown → empty; else all, at the same time. One that fails gives an empty list and a warning. Order of the connectors kept. | R:218-221, 254-263 |
| D2 | Without a search text the accounts to reconnect are asked at the same time (failure = none) and the rows are matched (M1–M5); an error there is logged, the list is still returned. | R:227-252 |
| D3 | `chatApp: true` on available chat apps. | R:264 |

### Matching rows (person's rows only)

| Id | Rule | TS |
|---|---|---|
| M1 | Rows `pending` or `connected` of this connector whose app the provider reports as connected, newest first by `createdAt`, `id`. | R:59-84 |
| M2 | The provider's account list is asked only if a row is `pending`; it fails → no row is changed for this reason. | R:87-95 |
| M3 | `plan_sync`: per reported app without a `connected` row one row to connect: with a known account list the one whose ref is in it, else the newest without an own ref; without a list the newest. Further `pending` rows whose own ref is live are connected too. | S:80-125 |
| M4 | To revoke: other `pending`/`error` rows, except a `pending` one younger than 15 minutes, and a `pending` one of unknown age of an app that was connected before. | S:20-28, 126-152 |
| M5 | One transaction: lock the rows to connect in the order of their ids; per row the policy (`allow_connected_tool`; refused → stays `pending`), `pending` → `connected`; then revoke `pending` ones; then `connected` rows whose ref the provider reports dead → `error`. Every write names Space, user and the old status. | R:98-152 |
| M6 | A security event `connections.catalog` only for rows this call connected. | R:153-157 |

### Rename, tools

| Id | Rule | TS |
|---|---|---|
| N1 | Row as in CON-12 R1, else NOT_FOUND; new name; taken in the organization → the CONFLICT of CON-11 B6. Change published. | R:328-342 |
| T1 | `tools {connectorId, provider}`: unknown connector or no `connected` row (app without case, oldest first) → empty. | R:346-358 |
| T2 | The connector lists the app's tools with these accounts. Left out are batch tools and the three catalog tools. | R:359-371 |
| T3 | One entry per approval key without case (`appToolApprovalKey(route)`, else the tool's name): the first wins, but `readOnly` becomes false if any says false. Name = the route's tool name for account tools. | R:372-386 |
| T4 | Caller gone → empty, otherwise the error. | R:387-395 |

## Access

Own rows: person and Space. Organization rows: Space of the organization; rename needs the role, read in the transaction.

## Transactions and order

Provider calls before the transaction of M5, never inside. Connection rows before the policy row.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant`. Row security separates spaces, not people: every statement names `userId` too. The organization policy shows organization rows to every member who is not a guest, also for writing: rename checks the role in the code.
- A rename that meets `connections_organization_name_key` answers as a taken label. Set `updatedAt` on update.
- Restricted login test: list and rename as owner, member and guest.

## Build steps

1. `plan_sync` as a pure function with the cases of the TS tests. 2. List and health. 3. Directory. 4. Rename, tools.

## Acceptance tests

1. List: person A, person B in the same Space, organization row as member and as admin. (L1, L2)
2. 50 lists at once → one provider request; after an update of a row → a new one. (H1)
3. Provider hangs → answer within 5 s with stored states. (H1)
4. `plan_sync`: two pending rows with and without list, one 14 and one 16 minutes old. (M3, M4)
5. Blocked app stays `pending`. (M5)
6. Dead account → `error`, a row of another person with the same ref unchanged. (M5)
7. Search text → no row is changed. (D2)
8. Same tool from two accounts, one says read-only and one not → one entry, `false`. (T3)
9. Rename to a taken name; by a member. (N1)

## Traps

- H1 must not keep a request alive that holds the caller's cancel signal: the first caller may leave, the others wait on.
- `updatedAt` is written by M5 also: then the key of H1 changes, as intended.

## Open points

- The list of available chat apps comes from the messaging packages. Until it exists, use an empty list and say so.
