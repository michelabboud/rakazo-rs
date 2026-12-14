# MTG-7 · Connecting a person's calendar for meetings

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases), MTG-4 (provider configuration, signature check, bot request body) |
| Grade | **C** (sign-in with an outside account, secrets). Acceptance cases 1-12 are written by Ari or Opus before the run; deep review of the package |
| Size | 3 procedures, 2 web routes, 1 provider client; about 1,200 new lines |
| Files you may create or edit | create `crates/core/src/meeting_calendar.rs` (types and trait), `crates/adapters/src/meetings/recall_calendar.rs`, `crates/adapters/src/meetings/calendar_emulator.rs`, `crates/db/src/meeting_calendar_auth.rs`, `bins/api/src/rpc_meeting_calendar_pg.rs`, `bins/api/src/meeting_calendar_http.rs`, `crates/adapters/tests/meeting_calendar_provider.rs`; edit `crates/adapters/src/meetings/{mod.rs,config.rs}` |
| Shared lines | `lib.rs` of core, db and api: one module line each · `app.rs`: the service for the mount below and, when a calendar provider is configured, `meeting_calendar_http::router` · `pg_procedures.rs`: `meetingCalendar/status`, `meetingCalendar/begin`, `meetingCalendar/complete` |
| Mount | The three paths are in `bins/api/src/rpc_meetings2.rs`. The two web routes are new. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**Z** = `packages/adapters/src/meetings/calendar/calendar-authorization.ts`, **W** = `apps/api/src/meetings/calendar/calendar-routes.ts`, **F** = `packages/adapters/src/providers/meeting/recall/calendar-provider.ts`, **K** = `packages/contracts/src/meetings/calendar.ts`.

## Scope

`meetingCalendar/status`, `begin`, `complete`; `GET /api/meetings/calendar/oauth/desktop`, `GET /api/meetings/calendar/oauth/callback`; the calendar provider client and its emulator.

Not in it: the sync, the webhook, `disconnect` (MTG-8); `upcoming`, `select`, `skip`, `removeSeries` (MTG-9).

## Today in Rust

`bins/api/src/rpc_meetings2.rs` answers from memory with a fixed code. `bins/api/src/auth_guard.rs` `ActorContext` has `actor` and `session_id`. Contract types: `rakazo_contracts::meetings::{MeetingCalendarBeginInput, MeetingCalendarClientKind, MeetingCalendarCompleteInput, MeetingCalendarStatusOutput}`.

## Tables

- `meeting_calendar_authorizations`: `id` (the state), `spaceId, userId, botId` null, `expiresAt`, `sessionId` null. Unique `(spaceId, userId)`.
- `meeting_calendar_connections`: `id, spaceId, userId, provider, externalCalendarId` null, `disconnecting` bool, `createdAt`, `eventsDigest` null. Unique `(spaceId, userId)` and `(provider, externalCalendarId)`.
- A pending sign-in goes by cascade with its space or person. A connection has **no** foreign key: it outlives both, so that the provider can still be disconnected. `botId` and `sessionId` have none either.
- The refresh token is never stored here: it goes to the provider in one call. Nothing is sealed.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| G1 | `status`: no calendar provider or space not enabled → `{available:false}` without looking at the bot. Else the caller must be able to see the bot (the general "get bot" rule and its error), then `{available:true}`. | W:46-50 |
| G2 | `begin` and `complete` without a provider: 404 "Calendar scheduling is unavailable."; `begin` checks the bot first. | W:39-43, 57-72 |
| G3 | `begin`: space not enabled → 403 "Calendar scheduling is unavailable in this Space.". A connection already exists → 409 "Disconnect the current calendar before connecting another.". | Z:55-67 |
| G4 | State: `<client>-<random uuid>`; for desktop `desktop-<port>-<uuid>`, port 49152-65535. | Z:68-71, 277-282; K:47-56 |
| G5 | Desktop needs a session, a valid port and an https web address: else 400 "Desktop calendar sign-in requires a public HTTPS address.". `exact` needs a session: else 400 "Start the calendar sign-in again.". | Z:73-83 |
| G6 | One pending sign-in per person and space: a new one replaces the old. It lasts 10 minutes. `sessionId` is kept for desktop and exact, `botId` for web only. | Z:84-94 |
| G7 | Proof key: verifier = base64url HMAC-SHA256 (state key) of `meeting-calendar:<state>`; challenge = base64url SHA-256 of the verifier. The verifier is never sent to the client. | Z:268-275, 284-288 |
| G8 | Web, mobile, exact get the provider address at once. Desktop gets the launch address on our server with `state` and `redirect_uri` = `http://127.0.0.1:<port>/meeting-calendar/callback`. | Z:96-102 |
| G9 | Provider address: Google sign-in with the two read scopes, offline access, consent prompt, S256. Redirect is always `<web origin>/api/meetings/calendar/oauth/callback`. | F:127-150; Z:290-292 |
| G10 | Both web routes answer with `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. | W:106-107, 117-118 |
| G11 | Launch route: exactly one `state`, else 400 "Invalid calendar authorization."; valid handoff → 303 to the provider; else 400 "Return to Rakazo and start calendar sign-in again.". | W:105-114 |
| G12 | A handoff is valid when the pending sign-in has a session, is not expired, its space is enabled, the session is still that person's and alive, and the person is an active member of a space that is not being deleted. | Z:109-135 |
| G13 | Callback: repeated `state`, `code` or `error`, missing or over-long state (128) or code (8,192) → 400 "Invalid calendar authorization.". | W:116-124 |
| G14 | `error` or no code maps to denied (`access_denied`), unavailable (`temporarily_unavailable`, `server_error`) or failed. | W:19-29, 125 |
| G15 | Exact and mobile states: 303 to the app's own address with `state` and `code` or `error`. The code is not redeemed here. | W:126-136; K:11-12 |
| G16 | Desktop: valid handoff and a code or an error, else 400; 303 to the loopback address with the code, or one of the three marker words of K:8-10 as code. | W:137-145 |
| G17 | Web: denied → 303 `/app`; unavailable → 503 "Calendar sign-in is temporarily unavailable."; otherwise no code → 400 "Calendar authorization did not complete."; not signed in → 401 "Open Rakazo in this browser and sign in, then connect your calendar."; another prefix → 400 as G13. | W:146-154 |
| G18 | Web, signed in: the pending sign-in must belong to this person and not be expired, and the person must be a member of its space: else 400 "Start the calendar sign-in again.". Success: 303 to `/app/<bot>?meeting-calendar=1`, or `/app`. Client errors are shown as text with their status. | W:155-164; Z:137-159 |
| G19 | `complete` consumes the pending sign-in by deleting it: same person, space, state, unexpired; desktop and exact only with the same session; others only where no session is stored. Nothing deleted → 400 "Start the calendar sign-in again.". | Z:161-189 |
| G20 | In that transaction: a connection exists (also when only the unique key on space and person tells) → 409 "A calendar is already connected in this Space."; member, person and space are locked `FOR SHARE`; not active → 403 "Calendar access is no longer available."; then the connection row without a calendar id and the job `meeting.calendar-sync` at +25 s. | Z:190-210 |
| G21 | Then the code is redeemed and the calendar created, within 20 s, under the lease `meeting-calendar:<connection>` (30 s). The connection reference is `<id>.<base64url HMAC of meeting-calendar-connection:<id>>`. | Z:26-31, 166-221; F:152-183, 225-266 |
| G22 | Definite refusal: row and job are removed, 400 with the provider client's text ("Could not authorize the calendar. Start sign-in again." or "The provider rejected the calendar connection."). Before any calendar could exist (exchange failed, 401, 403, 429): row and job removed, 503 "Calendar sign-in is temporarily unavailable.". | Z:222-252; F:241-264, 415-421 |
| G23 | Any other failure: row and job **stay**, 503 "Calendar sign-in could not be confirmed. Check the connection in Rakazo.". MTG-8 finds out whether a calendar was made. | Z:223-235 |
| G24 | Success: the calendar id is stored, a `disconnecting` flag set meanwhile stays; then a first sync is started (MTG-8; until then the job stays). | Z:254-265 |
| G25 | Provider client: every path, page following, error class and limit of the TS file; pages only on the same origin and path, no repeated page; 409, 429, 507 give a retry delay (`Retry-After` or 30 s). | F:185-223, 268-434 |
| G26 | Events: title trimmed and cut at 300 without splitting a character; `cancelled` when deleted or marked so; `declined` when the person declined; `raw` may be JSON text. | F:33-110 |
| G27 | Configuration: `MEETING_CALENDAR_CLIENT_ID` and `_SECRET` both or none; `MEETING_CALENDAR_WEBHOOK_SECRET` defaults to the meeting one and must start with `whsec_`. State key = the meeting signing key of MTG-4 (verify in TS where the service is built, `apps/api/src/app.ts`). | `packages/adapters/src/providers/meeting/recall/configuration.ts:20-39` |

## Access

`begin` and `complete` act for the caller in the caller's space only. The two web routes have no actor; they rely on G12 and G18. A connection belongs to one person in one space; nobody else sees that it exists.

## Transactions and order

G19 and G20 are one transaction guarded by `assert_lease_held`. No transaction is open during G21. G22 is one transaction (row and job). G24 is one update guarded by the lease.

## Build steps

1. Types and `pub trait MeetingCalendarProvider` in core (methods of `packages/adapter-kit/src/meeting-calendar.ts:35-73`; `list_events` returns a full list instead of a stream, at most 20,000 events, else an error).
2. Provider client with injectable base addresses, and the emulator (`recall/calendar-emulator.ts`).
3. `meeting_calendar_auth.rs`: `begin`, `handoff`, `complete_from_browser`, `complete`.
4. Handlers, web routes, mounts.

## Acceptance tests

`bins/api/tests/pg_meeting_calendar_sign_in.rs` (written before the run), provider on a loopback server.

1. Each client kind: address, stored row, lifetime. 2. A second `begin` invalidates the first state.
3. Complete over the web, as mobile, as desktop: one connection; after `restart()` still there.
4. Desktop or exact state completed from another session, or without one: refused, the pending row stays.
5. State of another person, of another space, expired, used twice, used twice at the same time.
6. The session ended, the member left, the account was deactivated, the space is being deleted: between begin and launch, and between begin and complete.
7. Every refusal and failure class of G22 and G23, with the remaining rows and jobs.
8. The connection is marked `disconnecting` during the exchange: the flag stays, the id is stored.
9. Both routes: each text and status of G11-G18; headers of G10.
10. The verifier, the code and the refresh token appear in no row, no job, no log line and no answer.
11. `status`: not configured, not enabled, unknown bot. 12. Signed out: 401 on all three procedures.
13. Provider client: pagination rules, retry delay, events of G26 (`crates/adapters/tests/meeting_calendar_provider.rs`).

## Traps

- The deletion in G19 is the claim. A read followed by a delete is not enough.
- Query parameters must be counted, not only read: the second value must not be ignored.
- The session of a web sign-in is not stored, but G18 still binds it to the person.
- `expiresAt` is compared with the server's clock in TS; here compare in SQL.

## Open points

- Google's and the provider's live behaviour: the coordinator signs in once with a real account before release.
