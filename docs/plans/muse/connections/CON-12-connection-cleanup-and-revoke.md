# CON-12 · Removing connections: revoke, the three cleanup jobs, and an organization's connections

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-10 (connector trait, gate, settings, fake), ORG-1 (`security_events`, `space_changes`) |
| Grade | C — ends access at a provider; a lost removal leaves a live authorization nobody sees |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `crates/db/src/connections.rs`, `crates/adapters/src/apps/{scope,cleanup,revoke}.rs`, `bins/api/src/rpc_connections_pg.rs` (created here with `revoke`; CON-11 and CON-24 add to it), `bins/worker/src/connection_cleanup.rs`, `crates/adapters/tests/pg_connection_cleanup.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod connections;` · `crates/db/src/queue.rs`: one new function `cancel_in(tx, replace_key)` (same SQL as `cancel`) and `enqueue_in` made `pub` · `bins/worker/src/main.rs` or where handlers are registered: three `register` calls · `pg_procedures.rs`, `lib.rs`, `app.rs`: `connections/revoke` |

## Scope

Procedure `connections/revoke`; jobs `connection.cleanup`, `connection.hosted-sign-in-cleanup`, `connection.organization-cleanup`; the library that CON-11 uses for what a failed sign-in leaves behind; `clean_organization_connections`, called by the deletion of an organization (ORG-21).

Not here: begin, complete (CON-11); list, catalog, rename, tools (CON-24).

## Today in Rust

- `bins/api/src/rpc_mcp2.rs` routes 2526-2562: sample data. Keep for memory mode.
- No handler for the three jobs: a job written by TS is not claimed by the Rust worker (`claim_supported` asks for registered names), so registering them is the switch.

## Tables

`connections`: `id`, `spaceId?`, `userId?`, `organizationId?`, `connectorId`, `provider`, `displayName`, `status` (`pending`, `connected`, `error`, `revoked`), `secretId?`, `providerRef?`, `metadata` jsonb, `createdAt`, `updatedAt` (set on every update). A row of an organization has no `spaceId` and no `userId`.
`metadata` of a sign-in: `{state?, attempt, priorAccountIds?: string[], expiresAt?: text}`.

**Meaning of `providerRef`:** none = begin saved nothing; equal to `provider` ("slug ref") = the provider could not name one account; anything else = one request or account.

## Behaviour

`F` = apps/api/src/integrations/connection-flows.ts, `U` = packages/adapters/src/integrations/connection-cleanup.ts, `J` = packages/adapter-kit/src/background-jobs.ts, `O` = apps/api/src/integrations/organization-connection-deletion.ts.

### Scope and lock (`scope.rs`)

| Id | Rule | TS |
|---|---|---|
| L1 | `Owner {space_id, user_id, organization_id?}`. Rows of an owner: with an organization `organizationId = … AND userId IS NULL AND spaceId IS NULL`, else `userId = … AND spaceId = …`. The app is compared without case for an organization, exactly for a person. | U:33-41 |
| L2 | Key: `organization:<org>\|provider:<app lower case>` or `space:<s>\|user:<u>\|connector:<c>\|provider:<app>`. Lock `pg_advisory_xact_lock(hashtext('connection-provider'), hashtext(key))`; the `try` form for cleanup and polling. | U:95-125 |
| L3 | `provider_lock_transaction(key, wait, work)`: the gate of CON-10 with this key, then a transaction of at most 60 s; `wait` default 60 s. | U:44, 132-143 |
| L4 | **Named exception to the rule "no network call inside a transaction":** revoke, the cleanup jobs, begin's second step and complete call the provider while holding this lock. It is what prevents one flow from deleting an account that another is saving. The gate and the 60 s keep it bounded. Do not "improve" it by moving calls outside. | U:43-58 |

### Removing what is left over (`cleanup.rs`)

| Id | Rule | TS |
|---|---|---|
| D1 | `authorization_in_use(tx, scope, ref)`: an active row (`connected`, `pending`, `error`) of the scope with this `providerRef`. Asked before every removal by id, under the lock. A database error is an error, never "no". | U:184-205 |
| D2 | With a ref: in use → done. Connector can cancel → `cancel_authorization(ref)`, done. Else resolve the ref to an account (or take the ref itself); no account → done; the account is another id and in use → done; else `revoke(account)`. | U:212-240 |
| D3 | Without a ref: connector cannot remove unreferenced accounts → done. Else take the active rows of the scope. Any with a slug ref or no ref → `undecided`; an `error` row without ref does not count. Else `revoke_unreferenced(app, refs to keep)`. | U:152-167, 247-267 |
| D4 | `leftover(connector, scope, state)`: empty state → nothing; state ≠ app → cleanup with ref; state = app → cleanup without ref, only if the connector removes unreferenced accounts. | U:170-182 |
| D5 | Direct attempt: waits 2 s for the gate, takes the lock with `try`; not free → `busy`. Provider budget 45 s, starting with the call. Done and a ref given → the backup job of that key is deleted **in the same transaction**. Without a ref the job stays. | U:50-53, 381-400, 428-445 |
| D6 | Backup job at now + 62 s. After `busy` again at + 15 s, after `undecided` at + 10 min. | U:56-86 |

### Jobs

| Id | Rule | TS |
|---|---|---|
| J1 | Keys: `connection.cleanup:` + JSON array `[space, user, connector, provider, ref or null]`; `connection.organization-cleanup:` + `[organization, connector, provider, ref or null]`; `connection.hosted-sign-in-cleanup:<connection id>`. No blanks in the JSON. 125 attempts. With an organization in the payload the second name is used. | J:779-813; U:352-363 |
| J2 | Payload fields and checks as in J:364-388. An invalid payload is a permanent failure with a log line. | J:364-388 |
| J3 | Connector not registered in this deployment → error line `connection cleanup abandoned: this deployment has no such connector; remove the authorization at the provider by hand` with the references, job finished. | U:478-488 |
| J4 | Connector without credentials → again no sooner than 10 min. | U:489-495 |
| J5 | `legacyIssuedAt` with a connector that has a sign-in lifetime: while that time is not over → again after the rest. | U:496-500 |
| J6 | Under the free scope: credentials changed → `busy`. `removeUnreferenced` → D3. `connectionId` → the row must still be `revoked`, of this owner, connector and app; then H1; no such row → done. Else D2/D3. | U:501-540 |
| J7 | `busy`: a hosted job again after 2 s; the other two put themselves anew under their key at + 15 s and finish, so no attempt is used up. In Rust a job that replaces itself uses `enqueue_after_claim`. | U:541-547 |
| J8 | `undecided` → again no sooner than 10 min, as an attempt. | U:548-551 |
| J9 | Any error → retry. Waiting time: `exp(min(attempt, 10))` seconds, and at least the time asked for by J4, J5, J8. | J:456-471 |
| J10 | After the last attempt one error line `connection cleanup gave up; remove the authorization at the provider by hand` with space, user, connector, provider, ref, attempts and the cleaned reason. Pattern for the last attempt: `bins/worker/src/cleanup.rs:407`. | U:566-585 |
| J11 | The jobs work although the Space, the person or the organization no longer exist. | packages/adapters/src/runs/wakeups/background-job-handlers.ts:282-307 |

### Cancelled hosted sign-in (`settle_revoked_sign_in`)

| Id | Rule | TS |
|---|---|---|
| H1 | Only for a slug ref and a connector that lists accounts before a sign-in. Metadata unreadable → `unverified` (the job ends; begin refuses). | U:301-309 |
| H2 | End = `expiresAt`, else `updatedAt` + lifetime of old links, else never. Not over → CONFLICT `Wait for the previous sign-in link to expire, then try again.` | U:310-319 |
| H3 | With a recorded list: accounts now minus that list. Exactly one, not the app slug, not in use → `revoke` it. More than one → warning, nothing removed. | U:321-346 |
| H4 | Afterwards `providerRef = NULL`. | U:348-349 |

### `connections/revoke`

| Id | Rule | TS |
|---|---|---|
| R1 | Find the row: own row of this Space, or of the organization the Space belongs to; for the second the caller must be owner or admin, else FORBIDDEN `Only organization owners and admins can manage shared connections.` | F:556; apps/api/src/integrations/connection-ownership.ts:26-48 |
| R2 | The connector is prepared before the transaction, only for an active row. | F:560-563 |
| R3 | No row, or already revoked → `{ok:true}`, no provider call. | F:584, 614 |
| R4 | Lock scope, row again, role again; lock the row (organization) or all active rows of the scope (person); set `revoked` if still active. | F:576-614 |
| R5 | Organization, `pending`, without a ref or with a slug ref: recorded list and end → hosted job at the end, done. Metadata unreadable → done. Else, connector lists before sign-in → done. | F:616-642 |
| R6 | Slug ref (or none) while another row of the scope is `connected`, `pending`, or `error` with a ref → only this row lets go. An account ref used by another active row → the same. | F:644-665 |
| R7 | Credentials changed since R2 → CONFLICT `Integration credentials changed; retry.` No connector → BAD_REQUEST `Connector <id> is not configured`. | F:670-681 |
| R8 | The provider call ends at 45 s after the transaction began; less than 10 s left → busy (SERVICE_UNAVAILABLE `Try again in a moment.`). The call is `revoke(ref or app)`. | F:547-549, 682-694 |
| R9 | The call fails: roll back when the ref was a slug, when the connector says nothing was deleted yet, or when the failure is clear. Otherwise (time-out, cut off, network) the row stays `revoked`, the cleanup job for the ref is written in the same transaction, and the caller gets the error after the commit. | F:59-80, 695-709 |
| R10 | Afterwards space change `integrations` to the Space, or to every Space of the organization. An error of publishing is only logged. | F:714; connection-ownership.ts:59-80 |

### Connections of a deleted organization

| Id | Rule | TS |
|---|---|---|
| X1 | `clean_organization_connections(deps, owner, lease)`: every app with a `providerRef`, without case, one after the other; before each the lease is checked; inside the lock it is checked again in the transaction. | O:22-35 |
| X2 | Slug ref and not `connected` → hosted job at its end with `removeUnreferenced: true`; without an end now, with `legacyIssuedAt = updatedAt`. Metadata unreadable → skipped. | O:44-63 |
| X3 | Every other row: cleanup job at + 62 s, and the same cleanup is tried at once after the commit; a failure puts the job to now. Failures do not stop the deletion. | O:64-71, 80-89 |
| X4 | All rows of the app become `revoked` in that transaction. | O:73-76 |

## Access

Personal rows: own user **and** own Space. Organization rows: role read in the same transaction. Jobs trust only their payload plus the rows they find. Logs carry ids and refs, never keys.

## Transactions and order

Gate → transaction → scope lock → organization role → row locks → status → provider → job → commit. Never take the gate while holding a pool connection. The lock of one scope is never taken while holding another one.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- Procedure: as CON-11. Jobs have no person: they run in a `rakazo_db::system_tx` and name the scope of the payload (person and space, or organization) in every statement.
- `connections.secretId` has **no** foreign key: delete the secret row in the transaction that ends the connection. Rows go with the space or organization; a job that finds none still cleans up at the provider from its payload.
- `updatedAt` of `connections` has no default: set it on insert and on update from the database clock.
- Restricted login test: revoke, and each of the three jobs.

## Build steps

1. `connections.rs`: row type, owner conditions, find, count in use. 2. `scope.rs`. 3. `cleanup.rs` with the fake connector. 4. Handlers. 5. Revoke. 6. Organization.

## Acceptance tests

Must exist before the run: 1–9.

1. Two rows with the same account; one is revoked → no provider call; then the other → one call. (R6, D1)
2. Slug ref with a pending sibling → row revoked, no call. (R6)
3. Provider time-out after the delete began, with an account ref → row `revoked`, job exists, caller sees the error; "nothing deleted yet" → row as before, no job. (R9)
4. Member of the organization without a role, admin of another organization, other person of the same Space. (R1)
5. Role taken away while waiting for the lock → FORBIDDEN, row unchanged. (R4)
6. Sibling `pending` without ref → `undecided`, nothing removed; `error` without ref does not block. (D3)
7. Scope held by another transaction → `busy` within 3 s; job stands again under its key with attempt 0. (J7, D5)
8. Direct removal done → its job is gone; a job for the same key written later stays. (D5)
9. Hosted: before the end, one new account, two new accounts, new account in use. (H1–H4)
10. Keys equal to strings produced by TS, with a quotation mark and a non-ASCII letter in the app. (J1)
11. Organization with three apps, one failing; lease lost after the first. (X1–X4)
12. Last attempt: one error line, no key in it. (J10)

## Traps

- `hashtext` gets the key as text; `|` is part of it. The connector is not part of the organization's key.
- The old worker and the new one may both run: never change the payload or the key.
- "Clear failure" in TS is decided by the text of the error. In Rust decide by kind: time-out, cancelled, connect or transport error = unclear; an HTTP answer = clear.

## Open points

- `SecurityEvent` for revoke: TS writes none. Keep it so.
