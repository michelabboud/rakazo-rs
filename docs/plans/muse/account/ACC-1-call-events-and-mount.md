# ACC-1 · What every successful call leaves behind, and one mount for the account areas

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the example area (T6), ORG-1 (`security_events`, `change_signals`, `rpc_effects`; runs directly before this package). `audit_events.rs` comes from TOOL-1 and `space_changes.rs` from MEM-1; ORG-1 extends both |
| Grade | **B** |
| Size | no procedure of its own except `security/events`; 3 middlewares; about 800 new lines without tests |
| Files you may create or edit | create `bins/api/src/call_events.rs`, `bins/api/src/rpc_account_pg.rs`, `bins/api/tests/pg_call_events_acceptance.rs`; edit `bins/api/src/rpc_effects.rs` (made by ORG-1) |
| Shared lines | `bins/api/src/lib.rs`: `mod call_events; pub(crate) mod rpc_account_pg;` · `bins/api/src/app.rs` `build_router`: the three lines of step 4 · `bins/api/src/pg_procedures.rs`: `security/events` |

## Scope

1. The call of `rpc_effects::after_success` for **every** successful signed-in procedure of its tables, in one place. Today no procedure sends a roster signal, a space signal or a security event, apart from two webhook-secret calls; most of those procedures already run on PostgreSQL (`threads/*`, `bots/*`, `apiKeys/*`, `routines/*`).
2. The rest of the security-event table: ORG-1 holds only the entries of its own procedures.
3. `/rpc/security/events`.
4. The security event for a failed sign-in and for a rate-limited `/api/auth` call.
5. One dispatch point for the PostgreSQL versions of this plan's procedures, so that ACC-2 to ACC-18 add one line each and never edit the same large file.

Not in it: the writers themselves and the rules for which organisation gets an audit row (ORG-1). Reading, exporting, pruning and forwarding the audit log (ACC-2). Events that TS records inside a handler (connections, organisations, the auth library): the area that owns the handler writes them with the functions of ORG-1. The stream `notifications/subscribe`.

## Today in Rust

- ORG-1 delivers `rpc_effects::{after_success(pool, caller, actor, procedure, input, output), caller(headers, client_ip)}`, `rakazo_db::security_events::{record, SecurityEvent, Caller}`, `rakazo_db::change_signals::{roster, organization}`, `rakazo_db::space_changes::{publish, preferences_scope, vault_scope, DEPLOYMENT_MODEL_SCOPE}`. Use them as they are; do not write a second writer.
- `bins/api/src/rpc_bots2.rs:2785` `record_webhook_reveal` writes one row to each event table by hand. Leave it; see Traps.
- `bins/api/src/rpc_registry_fill.rs` answers `security/events` from memory.
- Reuse: `bins/api/src/client_ip.rs` `ClientIp` (request extension), `bins/api/src/auth_guard.rs` `ActorContext` (request extension), `bins/api/src/rpc_pg.rs`, the envelope parsing of `rpc_misc2::handle_envelope`.

## Tables

Written through ORG-1 only: `security_events`, `audit_events`. Nothing else.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| E1 | The table `AUDITED_PROCEDURES` has 49 entries: event type, optional `kind`, optional input fields. Copy the ones that ORG-1 did not add, entry by entry. Names use dots (`apiKeys.revoke`). | `apps/api/src/auth/security-audit.ts:19-136` |
| E2 | No event when the output is an object with `removed` equal to `false`. | 182 |
| E3 | Metadata starts with `procedure`, then `kind`. Each listed field is read from the input by its dotted path and stored under its **last** segment, only when the value is a string, a boolean or null. | 184-192 |
| E4 | `deployment.update` adds `changed`: the names of the given input fields, sorted, joined with `,`. `mcp.assignments.approve` adds `decision: "allow"`, `mcp.assignments.dismiss` adds `decision: "deny"`. | 193-200 |
| E5 | The event carries the actor's `userId` and `spaceId`, the resolved client address and the `User-Agent` header of the request. | 201 |
| E6 | Order after a success: the security event is written before the answer is given; the roster signal and then the space signals are sent without waiting for them. A refused or failed call sends nothing. | `apps/api/src/routes/context.ts:706-715` |
| E7 | Nothing of this changes the answer: a failed write is logged by ORG-1 and the caller gets the same status, headers and bytes. | `packages/db/src/account/security-events.ts:90-99` |
| R1 | `/rpc/security/events` always answers 403 `FORBIDDEN` for a signed-in caller, after the input check (`type`; `ip` ≤ 64; `userId` ≤ 128; `cursor` ≤ 128; `limit` 1 to 500). | `apps/api/src/routes/account.ts:398-402`; `packages/contracts/src/account/security-events.ts:65-72` |
| L1 | An `/api/auth` answer with status 429 records `rate_limit.hit` with the client address and metadata `{path}`, at most once a minute for each pair of address and path. The memory of pairs is cleared when it holds 10,000. | `security-audit.ts:210-230` |
| L2 | Any other answer with status 400 or higher on `/sign-in/email`, `/sign-in/email-otp`, `/passkey/verify-authentication` records `auth.sign_in.failed`; on `/sign-up/email` `auth.sign_up.failed`. Metadata: `path`, `status`, `reason` = the body's `code` when it matches `^[A-Z0-9_]{1,64}$`, else null. The path has no `/api/auth` prefix. No user id. | 204-209, 231-250 |
| M1 | `rpc_account_pg::area` runs only in PostgreSQL mode. A procedure it does not know passes on with its body untouched. A procedure it knows never reaches the in-memory handler, also when it fails. | new |
| M2 | Input envelope, answer envelope and error envelope are those of the mounted handlers (`{"json":…}`), including the validation answer for a body that is no JSON. | `bins/api/src/rpc_misc2.rs` `handle_envelope` |

## Access

The middlewares run only for requests that passed the session guard, and `after_call` only for a 2xx answer. They act for the actor of the guard, never for an id from the input, except where ORG-1's table names one (for example `spaces.members.add`). `security/events`: R1. Without a session: 401 from the guard.

## Transactions and order

The handler commits first. Then the events. The wait for the security event is bounded by `rakazo_db::error::CHECKOUT_TIMEOUT`; after that the answer goes out and one warning is logged.

## Build steps

1. `bins/api/src/rpc_effects.rs`: complete the security table to 49 entries (E1 to E4). Add a unit test that counts 49 security, 41 roster and 16 space-signal entries and that finds each name in the procedure registry used by the registry test; a name that Rust does not have yet stays in the table and is listed in a `const NOT_YET: &[&str]` of the test.
2. `bins/api/src/call_events.rs`: `pub(crate) async fn after_call(State<PgPool>, request, next) -> Response`. For a `/rpc/` path whose dotted name is in none of the tables, call `next` and return. Otherwise keep a copy of the request body (limit `MAX_RPC_REQUEST_BYTES`), run the handler, and on 2xx read the JSON answer, call `rpc_effects::after_success`, and give the answer back unchanged.
   This middleware is the only caller of `after_success`; the handlers of other areas do not call it. Check with `grep -rn "after_success" bins/api/src`. A call you find in a handler goes out, with a line in the report.
3. Same file: `pub(crate) async fn auth_response(State<AuthAudit>, request, next) -> Response` for L1 and L2. `AuthAudit { pool, hits: Arc<Mutex<HashMap<(String, String), Instant>>> }`. Read the answer body only for a JSON answer of at most 64 KiB, and give it back unchanged.
4. `build_router`, only in PostgreSQL mode, before the guard's `route_layer` so that the guard runs first:
   `.route_layer(from_fn_with_state(pool, call_events::after_call))`, `.route_layer(from_fn_with_state(account_pg, rpc_account_pg::area))`, and `call_events::auth_response` around the `/api/auth` nest. `after_call` must enclose `area`, so it is added after it.
5. `bins/api/src/rpc_account_pg.rs`:
   ```rust
   #[derive(Clone)]
   pub(crate) struct AccountPg { pub pool: PgPool, pub auth: AuthStore, pub keys: Option<Arc<ContentKeyRing>>, pub web_origin: String }
   pub(crate) struct Call<'a> { pub context: &'a ActorContext, pub caller: Caller, pub input: &'a Value }
   /// None: not a procedure of these areas; the mounted router answers.
   async fn dispatch(pg: &AccountPg, procedure: &str, call: &Call<'_>) -> Option<Result<Value, RpcError>>
   ```
   `dispatch` is one `match` on the procedure path with one arm per procedure; this package adds only `"security/events"`. `pub(crate) const PROCEDURES: &[&str]` beside it lists the arms, and `area` reads the body only for a name in that list. The web origin comes from the setting that `auth_guard::origins` reads (`WEB_ORIGIN` / `RAKAZO_WEB_ORIGIN`), never a constant.
6. Add `pub(crate) fn preferences_changed(pg: &AccountPg, user_id: &str)`: spawns `space_changes::publish(pool, preferences_scope(user), SpaceChangeKind::Preferences)`. ACC-3, 4, 5 and 7 call it after their commits (`apps/api/src/routes/account.ts:335, 384, 434, 441, 489`).

## Acceptance tests

`bins/api/tests/pg_call_events_acceptance.rs`, fixture `support::with_area`.

1. `apiKeys/revoke` of an existing key: one `security_events` row (`credential.deleted`; metadata `procedure`, `kind`, `id`) with the request's user agent, and one `audit_events` row in the space's organisation with target type `api_key`. (E1, E3, E5)
2. The same call with an unknown id (404): no row. (E6)
3. `security_event_for` with the output `{removed:false}`: none. With `mcp.assignments.approve`: `decision: "allow"`. With `deployment.update` and three fields: `changed` sorted. (E2, E4)
4. A `PgListener` sees `roster-space:<space>` after `botSections/create` and `roster-user:<user>` after `threads/markRead`, `space-changes:<space>` with `messagePins` after `threads/setPin`. After a refused call: nothing within 500 ms. (E6)
5. Each of the three calls of case 4 leaves exactly one signal, and case 1 exactly one row of each kind. (step 2)
6. `security/events` as owner and as member: 403; signed out: 401; `limit` 501: the validation answer. (R1)
7. Sign-in with a wrong password: one `auth.sign_in.failed` with status and code, no audit row. 30 rate-limited calls within a minute: one `rate_limit.hit`. (L1, L2)
8. `security_events` renamed inside the test schema: `apiKeys/revoke` still answers 200 and the key is gone. (E7)
9. Status, headers and body of an audited call are byte for byte those of the same call without the layer. (E7)
10. An unknown procedure and a body that is no JSON get the same answers as before this package. (M1, M2)
11. Memory mode: none of the layers is mounted; the existing API tests stay green. (M1)

## Traps

- `bots.rotateWebhookSecret` is in the audited table, and `rpc_bots2.rs` currently writes its own row for a rotation. In TS the rotation event comes from the audited table via the middleware, `bots.ensureWebhookSecret` records `credential.created` in its handler only when it created one, and the reveal records `credential.revealed` in its handler (`apps/api/src/routes/bots.ts:657-704`). Remove any duplicate hand-written rotation event so that `bots.rotateWebhookSecret` goes through the middleware alone and each of the three calls leaves exactly one security event of the right type, with no skip list. Report the result.
- In axum the layer added last runs first. The guard must be added after these layers.
- Streaming answers (`threads/subscribe`, `notifications/subscribe`) never pass the buffering branch: they are in none of the tables.
- A failed sign-in has no user. Do not look one up by e-mail to fill the column.

## Open points

- TS writes sign-in, sign-out, password, passkey and device events inside its auth library (`packages/auth/src/index.ts:402-1002`, `identity-confirmation.ts:171`). Rust's auth routes do not. The writers of ORG-1 are enough; adding the calls is handed to the sign-in area (README).
- Settled: the middleware calls `after_success`, so that no area can forget it.
