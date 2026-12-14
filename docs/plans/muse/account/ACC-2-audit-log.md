# ACC-2 · Audit log: read, export, keep, forward

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1, ACC-1 |
| Grade | **C** (roles decide what is visible): acceptance tests 1 to 6 exist before the run |
| Size | 1 procedure, 1 web route, 2 worker reconcilers; about 800 new lines without tests |
| Files you may create or edit | edit `crates/db/src/audit_events.rs` (from ORG-1; add the reading half, or create `crates/db/src/audit_log.rs` if the file would pass 900 lines); create `bins/api/src/rpc_audit_pg.rs`, `bins/api/src/audit_export.rs`, `bins/worker/src/audit_log.rs`, `bins/api/tests/pg_audit_log_acceptance.rs`, `bins/worker/tests/pg_audit_log.rs` |
| Shared lines | `rpc_account_pg.rs` `dispatch`: `"audit/events" => Some(rpc_audit_pg::events(pg, call).await)` · `bins/api/src/lib.rs`: `mod rpc_audit_pg; mod audit_export;` · `app.rs` `build_router` (PostgreSQL mode): `.merge(audit_export::router(account_pg.clone()))` · worker `lib.rs`/`main.rs`: `audit_log::spawn(pool, stopping.clone())` · `pg_procedures.rs`: `audit/events` |

## Scope

`/rpc/audit/events`, `GET /api/audit-events/export`, the hourly removal of old `security_events` and `audit_events`, and the forwarding of audit events to a receiver that the operator configures.

Not in it: writing events (ORG-1, ACC-1), the billing audit table `billing_audit_events` (billing).

## Today in Rust

- `bins/api/src/rpc_account.rs` `audit_events` (about 1440) answers from memory. Contract types in `rakazo_contracts::account` (`AuditEvent*`, 478-543). `auth_guard::TrustedOrigins` and `bearer_token` for the origin rule.
- The worker has no reconciler for either table. `bins/worker/src/main.rs:200` shows how a loop is spawned and stopped.

## Tables

`audit_events` and `security_events` as in ORG-1. `audit_event_forwarding`: `id` text (always `default`), `lastCreatedAt` null, `lastEventId` null, `failures` int, `nextAttemptAt` null, `updatedAt`. Read: `member` (`organizationId`, `userId`, `role`), `spaces`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| Q1 | Input: optional `spaceId`, `actorId`, `action`, `cursor`, each at most 128 characters; `from`, `to` ISO date-times with an offset; `limit` 1 to 500, default 100. Anything else: the generic validation answer. | `packages/contracts/src/account/audit-events.ts:40-61` |
| Q2 | Who may read: a member, role not `guest`, of the organisation that owns the actor's space. Nobody else: 403 `FORBIDDEN`. | `packages/db/src/account/audit-events.ts:243-255`; `apps/api/src/routes/account.ts:405-406` |
| Q3 | `owner` or `admin` in the role list sees everyone's events. Another member sees only events with `actorId` = themselves; an `actorId` they ask for is replaced, not refused. | 256-266; `packages/db/src/spaces/organization-members.ts:145-148` |
| Q4 | Filters are equalities; `from` is inclusive, `to` exclusive. Always `organizationId` = the one of Q2, so events of all spaces of the organisation are included. | 268-286 |
| Q5 | A filter or cursor with a NUL character is refused with the generic validation answer; on the export route with 400 `Invalid filter`. No query is made. | contract line 40; 292-304 |
| Q6 | Order `createdAt` descending, `id` descending. The cursor is the id of the last event of the page before; the next page starts just after it in that order. An unknown cursor, or one of another organisation, gives an empty page. | 305-327 |
| Q7 | `nextCursor` = id of the last event when there are more, else null. | 328-332 |
| Q8 | Event shape: all 18 fields, null where empty, `createdAt` with milliseconds. An unknown `actorType` is answered as `system`, an unknown `outcome` as `success`. | 351-372 |
| Q9 | `metadata`: each value that is not a string, number, boolean or null is left out; the others stay. One warning for each row. | 380-396 |
| X1 | `GET /api/audit-events/export`: every answer has `cache-control: no-store`; refusals are plain text. | `apps/api/src/account/audit-export.ts:21-37` |
| X2 | Refused with 403 `Forbidden` before the session is read: a request with cookies and without a `Bearer` authorization whose `Origin` is not trusted; the same with no `Origin` and `sec-fetch-site` `cross-site` or `same-site`; and any cookie request without a non-blank `x-rakazo-space-id` header. | `audit-export.ts:26-31`; `apps/api/src/http/rpc-route.ts:113-145` |
| X3 | No session: 401 `Unauthorized`. No access by Q2: 403 `Forbidden`. A bad filter: 400 `Invalid filter`. Filters are query parameters with the rules of Q1, without `cursor` and `limit`; unknown parameters are ignored. | 32-37 |
| X4 | Before the first line an audit event is recorded: action `audit_log.exported`, actor = the user, the organisation, metadata = the filter after Q3. | 39-44 |
| X5 | The body is one JSON event per line (shape Q8), newest first, read in pages of 500, streamed. `content-type: application/x-ndjson`; `content-disposition: attachment; filename="rakazo-audit-log-YYYY-MM-DD.jsonl"` with today's UTC date. | 45-63; `audit-events.ts:336-349` |
| P1 | `SECURITY_EVENT_RETENTION_DAYS` default 90, `AUDIT_EVENT_RETENTION_DAYS` default 365. Trimmed; blank is the default; otherwise digits only, 1 to 36500, else the worker refuses to start with `<NAME> must be a whole number of days from 1 to 36500`. | `packages/db/src/history/retention-days.ts:9-23`; `security-events.ts:156-164`; `audit-events.ts:398-406` |
| P2 | Once at start and then at most once an hour rows with `createdAt` older than that many days are deleted; the count is logged when it is above zero. | `security-events.ts:166-204`; `audit-events.ts:408-416` |
| F1 | `AUDIT_LOG_WEBHOOK_URL` (trimmed) switches forwarding on. It must be `https`, or `http` to `localhost`, `127.0.0.1` or `[::1]`; otherwise the start fails with `AUDIT_LOG_WEBHOOK_URL must be an https URL`. `AUDIT_LOG_WEBHOOK_AUTHORIZATION` is sent as the `authorization` header when set. | `packages/adapters/src/webhooks/audit-forwarding.ts:26-39, 154-158` |
| F2 | Each pass: at most 10 batches of 500, oldest first (`createdAt`, `id`), only events older than 60 s, starting after the stored cursor. Nothing is sent while `nextAttemptAt` is in the future. | 15-17, 78-106 |
| F3 | A batch is a POST with `application/x-ndjson`, one event per line and a final newline, 10 s limit, redirects are not followed. Only a 2xx answer counts. Then cursor, `failures` 0 and `nextAttemptAt` null are stored and the next batch follows unless the batch was not full. | 107-141, 147-169 |
| F4 | A failure keeps the cursor, stores `failures + 1` and `nextAttemptAt` = now + min(30 s × 2^(failures−1), 1 h), logs `audit.event.forward_failed` with the count and the reason (`status <n>` or an error class, never a body), and ends the pass. | 112-128 |
| F5 | Pruning and forwarding are independent: a failure of one is logged as `audit.event.reconcile_failed` and does not stop the other. | 57-62 |

## Access

| Call | Who | Answer otherwise |
|---|---|---|
| `audit/events` | Q2, Q3 | 401 signed out, 403 otherwise |
| export | X2, X3, then Q2, Q3 | as X2, X3 |

The export route needs the actor of the session and of the `x-rakazo-space-id` header. The shared guard already resolves both; the cookie rules of X2 come first. If the guard answers before your handler can give X1's headers and texts, add the path to `NON_RPC_SESSION_EXEMPTIONS` in `auth_guard.rs` with the reason "Export checks its own session and answers in plain text" and resolve the actor with `ProductSessionGuard::resolver()`. Name that edit in the report.

## Transactions and order

Reads use one system-context read per page; pages are not one snapshot. The forwarder's network call runs without an open transaction. Only one worker may forward at a time: take `pg_try_advisory_lock(hashtextextended('audit-log-reconciler', 0))` on a dedicated connection for the pass and skip the pass when it is taken. (TS runs it on its one elected reconciler.)

## Build steps

1. Repository: `audit_access(pool, user, space) -> Option<AuditAccess{organization_id, only_actor}>`, `list(pool, org, filter, cursor, limit)`, `prune(pool, table, cutoff) -> u64`, forwarding state read and write.
2. `rpc_audit_pg.rs`: parse, access, list, map.
3. `audit_export.rs`: route and stream (`axum::body::Body::from_stream` over an async generator built with `futures::stream::try_unfold`); stop reading when the client goes away.
4. Worker `audit_log.rs`: `pub struct AuditLogConfig::from_env() -> Result<…>`, `pub async fn tick(pool, &config, http, now)`, `pub fn spawn(...)` with a 30 s tick. The HTTP client has redirects off. The receiver address comes from the operator, not from a user: `safe_http` is not used, so that a receiver on the operator's network works as in TS.

## Acceptance tests

`bins/api/tests/pg_audit_log_acceptance.rs`:

1. Owner and admin see events of all spaces and people of the organisation, newest first; a member sees only their own, also when asking for another `actorId`; a guest and a former member get 403; another organisation's events never appear. (Q2-Q4)
2. 7 events, three with the same time: pages of 2 give each exactly once in order; the last page has `nextCursor` null; a foreign cursor gives an empty page. (Q6, Q7)
3. `from`/`to` borders, `action`, `spaceId`; limit 0 and 501, a date without offset, 129 characters: validation answer. (Q1, Q4)
4. Unknown actor type, unknown outcome, metadata with an array value. (Q8, Q9)
5. Export as owner with a bearer token: every line parses, 1,201 rows arrive, file name, headers, one `audit_log.exported` event. As a member only own rows. (X1, X4, X5)
6. Export with cookies: without the space header, with a foreign `Origin`, with `sec-fetch-site: cross-site`: 403 and no new audit event. Signed out 401. Bad date 400. (X2, X3)

`bins/worker/tests/pg_audit_log.rs` (receiver = a local listener):

7. Rows around the cutoff; a second tick within the hour deletes nothing. Bad settings refuse. (P1, P2)
8. 1,200 events are sent as 500, 500, 200; an event 30 s old is not sent; a receiver that answers 500 once: cursor kept, `nextAttemptAt` about 30 s later, then delivered. A redirect counts as failure. (F2-F4)
9. Two ticks at once: every event arrives once.

## Traps

- The organisation comes from the actor's **space**, not from the person: someone with two organisations reads the log of the one they are in.
- `to` is exclusive and `createdAt` is compared in UTC; the columns of the deployed database have no time zone.
- Triggers on `audit_events` and `security_events` refuse every UPDATE, for every login. Removing old rows (P2) is a DELETE and stays possible; `billing_audit_events` refuses that too and is not part of P2.
- The pruning statement on a large table must not hold one transaction for minutes: delete in slices of 5,000 ids until a slice is short.
- In TS the metadata of the export event goes through the same filter as every event: the keys `from`, `to`, `spaceId`, `actorId`, `action` pass it.

## Open points

- TS has no second lock because one instance is elected. The advisory lock is this plan's replacement; if the worker gets an election of its own later, use that.
