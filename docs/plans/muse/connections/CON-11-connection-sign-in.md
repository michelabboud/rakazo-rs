# CON-11 · Connecting an app: begin, finish, share with an organization, sign in again

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-12 (scope, cleanup), CON-10, CON-1 or ACC-6 (`space_policy.rs`), ORG-1 |
| Grade | C — sign-in at other services, roles |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/{begin,complete,identity}.rs`, `crates/db/src/connections.rs`, `bins/api/src/rpc_connections_pg.rs`, `crates/adapters/tests/pg_connection_sign_in.rs` |
| Shared lines | `pg_procedures.rs`: `connections/begin`, `connections/beginForOrganization`, `connections/complete`, `connections/reconnectOrganization` |

## Scope

The four procedures. Not here: the card a bot posts in a chat (CON-23); using it calls these procedures.

## Today in Rust

`bins/api/src/rpc_mcp2.rs` (2526-2562) and `rpc_registry_fill.rs` (284-330) answer from samples. Keep for memory mode. `connectionLabelFrom` does not exist: build it here from packages/core/src/integrations/connection-catalog.ts:91-99 (80 UTF-16 units including the suffix, no half character, end trimmed).

## Tables

`connections` as described in CON-12. `metadata` while a result is missing is exactly `{"attempt": "<uuid>"}`.

## Behaviour

`F` = apps/api/src/integrations/connection-flows.ts, `C` = …/connection-complete.ts.

### Begin

| Id | Rule | TS |
|---|---|---|
| B1 | First the Space policy: tool `app:<provider>` must be allowed. | F:226 |
| B2 | Connector from the request or `composio`; none → BAD_REQUEST `Connector <id> is not configured`. | F:229-237 |
| B3 | First transaction (scope lock, waiting up to 60 s): for an organization the role is checked, then old pending rows (B4), then the row is chosen (B5), then the name (B6). | F:265-357 |
| B4 | Organization and a connector that lists accounts before a sign-in: each `pending` row must be over (`expire`, E1), else CONFLICT `Finish or remove the pending sign-in for this app first.` | F:289-307 |
| B5 | A `revoked` or `error` row is used again only if the scope has no `connected` and no `pending` row; latest first by `updatedAt`, `id`. Never for an organization with such a connector. Used row: name, `pending`, ref NULL, `{attempt}`. | F:310-313, 337-347; packages/adapters/src/providers/integration/composio/composio-connection-state.ts:66-73 |
| B6 | Organization: take the lock of its Spaces, check the role again, lock `organization-connection-label` / id; while the name is taken (without case, rows not `revoked`, the used row not counted) try ` 2`, ` 3`, … with the label function. A unique violation → CONFLICT, code `ORGANIZATION_CONNECTION_NAME_TAKEN`, `A connection with this name already exists in the organization.` | F:314-336; …/connection-ownership.ts:50-57 |
| B7 | Provider `begin` **outside** any transaction with callback `<web origin>/integrations/callback`. It fails → the row becomes `error`, only while its metadata is still exactly this attempt and status `pending`; then the error goes to the caller. An app without sign-in settings (`AuthUnavailable`) → its message, plus a warning. | F:366-415; apps/api/src/rpc-errors.ts |
| B8 | An address that is not http(s) → row `error`, leftover removed, SERVICE_UNAVAILABLE `The app returned an invalid sign-in URL.` The normalized address is returned. | F:428-438 |
| B9 | Second transaction: scope lock, role. Hosted sign-in of an organization: no other `pending` row (text of B4); the answer must have an end, else SERVICE_UNAVAILABLE `The sign-in link has no expiration.`; every `revoked` row with a slug ref is settled (CON-12 H1–H4), `unverified` → CONFLICT `The previous sign-in could not be verified.`; then the accounts existing now are listed as `priorAccountIds`. | F:443-484 |
| B10 | Organization: lock of its Spaces and role again after the provider calls. | F:485-489 |
| B11 | The row is written only while it is still this attempt's: `pending` if an address was given or completion is needed, else `connected`; ref = state or NULL; metadata `{state, attempt, priorAccountIds?, expiresAt?}`. | F:490-508 |
| B12 | Written: `allow_connected_tool(app)` in the same transaction (refuses if blocked meanwhile). | F:510 |
| B13 | Not written: the cleanup job for the leftover is in this transaction; afterwards a direct attempt; answer NOT_FOUND, for a reconnect CONFLICT `This connection changed. Try again.` | F:515-535 |
| B14 | The transaction fails: first the row `error` (B7), then leftover, then the error. | F:521-529 |
| B15 | Leftover = CON-12 D4 of the returned state; none for a hosted sign-in. Direct attempt as in CON-12 D5, with a backup job written before it, moved by `busy`/`undecided` (D6), to now after an error. It never hides the caller's error and does not stop when the caller hangs up. If not even the job could be written: error line `connections.begin leftover cleanup has no backup job; remove the authorization at the provider by hand`. | F:147-203, 416-418 |
| B16 | Answer `{connectionId, authorizationUrl or null}`. Connected at once → security event `connections.begin`. Always space change `integrations`. | F:537-543 |
| B17 | One info line `tool connection setup` per outcome with the nine outcome names. No address, no state. | F:242-261 |

### Expired hosted sign-in (`expire`)

| Id | Rule | TS |
|---|---|---|
| E1 | `pending`, slug ref, readable metadata, end passed, recorded list present, and no new account at the provider → row `revoked`, hosted cleanup job at the end. In every other case nothing. | F:88-123 |

### Finish (polled by clients)

| Id | Rule | TS |
|---|---|---|
| C1 | Row found as in CON-12 R1; none → NOT_FOUND. Connector missing → `Connector <id> is not configured`; not set up → `Integration provider is not configured`. | C:52-69 |
| C2 | Work is needed when the status is not `connected`, or for a personal row with a slug ref. Else the row is returned. | C:62-66 |
| C3 | Waits 2 s for the gate; gate or lock busy → the row as it is. | C:81-91, 387-391 |
| C4 | Inside: role, row again, credentials changed → CONFLICT `Integration credentials changed; retry.`, C2 again. | C:92-103 |
| C5 | `revoked`: hosted organization row without an own ref → returned. Else leftover is removed (own ref, or unreferenced accounts) with 45 s, not the caller's signal; `undecided` → job + 10 min; error → job now, written outside this transaction. Returned as `revoked`. | C:104-162 |
| C6 | Organization: expire (E1); expired → returned. | C:167-179 |
| C7 | `code` given and not `connected` → provider `complete {state: ref or app, code}`. Then `connection_ready`; false → the row. | C:181-186 |
| C8 | **Which account:** a ref that is not the slug is resolved alone, without exclusions. A slug ref: for an organization with a connector that can cancel → wait. Excluded are the recorded accounts and the accounts of all active siblings. Wait (return the row) when: an organization's hosted row has no recorded list; a sibling is `pending` without an own ref and this row is `connected` or has none either; a sibling's ref cannot be resolved. A `pending` sibling with an own ref is skipped if the connector can cancel. A sibling ref already in the recorded list is skipped. | C:192-256 |
| C9 | The provider cannot be asked → warning, the row as it is. Never "no account". | C:261-272 |
| C10 | No account found → wait, if organization, or own ref, or not `connected` with siblings. | C:274-282 |
| C11 | The ref is already held by another row (with a resolved account: a `connected` one) → this row `revoked` with that ref, answer is the other row. With an unresolved ref: wait. | C:285-308 |
| C12 | Same person at the service (D1) → this row `revoked`, cleanup job for its account, answer is the other row. Unclear → wait. | C:309-335 |
| C13 | Personal row: `allow_connected_tool`; refused → row `revoked`, cleanup job, change published, the policy's error. Organization: no policy check. | C:336-361, 393-396 |
| C14 | `connected` with the ref, only from the status read before; if the catalog connected it meanwhile, only the ref is stored. | C:362-385 |
| C15 | The change to `connected` writes the security event `connections.complete` once. Change published when connected, duplicate or expired. Answer: the connection as a DTO. | C:397-406; connection-ownership.ts:11-24 |
| D1 | Same account: only if the connector can tell identities. Compared with `connected` siblings that have an own, other ref; four at a time. No identity for the new one → no duplicate. A failure → wait. | …/connection-identity.ts:7-44 |

### Organization

| Id | Rule | TS |
|---|---|---|
| O1 | `beginForOrganization`: the organization of the caller's Space, role required; then begin. | apps/api/src/routes/connections.ts:316-321 |
| O2 | `reconnectOrganization`: row of the organization, not `revoked`, else NOT_FOUND. | C:413-414 |
| O3 | `pending`: without ref → text of B4. Else finish: `connected` → `{id, null}`; `revoked` → NOT_FOUND; still `pending` → text of B4. | C:415-422 |
| O4 | `connected` and the provider says it is healthy → `{id, null}`. The check: `load_reconnect_check` (packages/adapters/src/integrations/connection-context.ts:112-124). | C:423-433 |
| O5 | Else begin on the same row, keeping name and row; written only while status and `updatedAt` are unchanged. The old authorization is removed after the new one is saved: a different ref, not a hosted slug; if the new state is the slug, removal without ref. | C:434; F:364, 419-427, 490-497, 511-512, 536 |

## Access

See B1, B3, B10, C1, C4, C13, O1–O5. A person never sees another person's row, and an organization row only through a Space of it.

## Transactions and order

Scope lock → role → lock of the organization's Spaces → role → label lock → row. The policy row is taken after the connection row. `complete` and the second step of begin call the provider under the lock: the named exception of CON-12 L4. The first provider call of begin is outside.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- Personal rows: `Tenant`. Row security separates spaces, not people: every statement names `userId` too. Organization rows: a `rakazo_db::system_tx` with `organizationId` in every statement, because the Spaces of the organization are read and the role is checked in the code.
- `connections_owner_check`: organization alone, or person and space. The partial index `connections_organization_name_key` (`organizationId`, `lower("displayName")`, only rows with an organization that are not `revoked`) is the last word on a taken label: its violation is B6's answer. It is not a target for `ON CONFLICT` here.
- `updatedAt` of `connections` has no default: set it on insert and on update from the database clock. Sign-in times are compared in SQL with `clock_timestamp()`.
- Restricted login test: begin and complete for a person and for an organization; the same label in other letters at the same time gives one row.

## Build steps

1. Label function, `expire`. 2. Begin for persons, with the fake connector and each failure. 3. Begin for organizations. 4. Finish, rule by rule in the order of the table. 5. Reconnect.

## Acceptance tests

Must exist before the run: 1–8, 11.

1. App blocked in the Space: no row, no provider call. Blocked during the sign-in: row `revoked`, job. (B1, B12, C13)
2. Revoke between the two steps of begin → NOT_FOUND, row stays `revoked`, leftover removed. (B11, B13)
3. Two begins for one person: the second gets its own row; only a lone `revoked` row is used again. (B5)
4. Two pending sign-ins finish in both orders: each row holds its own account. (C8)
5. Provider down while asking for the account: status stays `pending`. (C9)
6. The same account connected twice by id, and by mail address. (C11, C12)
7. Member without role in begin, finish, reconnect; role lost between the steps. (B3, B10, C4)
8. Hosted: second sign-in refused; after the end allowed; an account that appears in between belongs to the old one. (B4, B9, E1)
9. Names `Mail`, `mail 2`, 80 characters with an emoji at the cut. (B6)
10. Poll while the lock is held: answer within 3 s. (C3)
11. 20 polls at the moment of connecting: one security event. (C15)
12. Reconnect healthy, unhealthy, changed meanwhile. (O2–O5)
13. Every outcome of B17 once; no log line has the address or state.

## Traps

- `metadata` is compared as a whole JSON value in B7 and B11.
- Waiting is not an error: clients poll and show the row.
- The order of C5–C14 is the safety. Do not merge steps.

## Open points

- The analytics event `tool_connected` (tool-connect-analytics.ts) belongs to the package that brings analytics; leave one call to a no-op function `on_tool_connected`.
