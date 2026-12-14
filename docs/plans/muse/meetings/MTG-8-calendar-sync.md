# MTG-8 · Keeping booked meetings in step with the calendar

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1, MTG-5 (quota, sessions), MTG-7 (provider, connections, signed reference) |
| Grade | **C** (one person's calendar, bookings shared between people, access that ends). Cases 4-12 are written by Ari or Opus before the run; deep review |
| Size | 1 procedure, 1 web route, job `meeting.calendar-sync`; about 1,400 new lines |
| Files you may create or edit | create `crates/db/src/meeting_calendar.rs` (rows, rules, booking key), `crates/db/src/meeting_calendar_sync.rs`, `crates/db/src/meeting_calendar_booking.rs`, `bins/worker/src/meeting_calendar.rs`, `bins/worker/tests/pg_meeting_calendar_sync.rs`; edit `bins/api/src/rpc_meeting_calendar_pg.rs` (`disconnect`), `bins/api/src/meeting_calendar_http.rs` (webhook) |
| Shared lines | `crates/db/src/lib.rs`: three modules · `pg_procedures.rs`: `meetingCalendar/disconnect` · worker `main.rs`: register `meeting.calendar-sync`, and one line that starts the pass of N29 · worker `lib.rs`: `pub mod meeting_calendar;` |
| Mount | `meetingCalendar/disconnect` is in `bins/api/src/rpc_meetings2.rs`. The webhook path is new. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**S** = `packages/adapters/src/meetings/calendar/calendar-service.ts`, **L** = `packages/adapters/src/meetings/calendar/calendar-rules.ts`, **W** = `apps/api/src/meetings/calendar/calendar-routes.ts`.

## Scope

`meetingCalendar/disconnect`; `POST /api/meetings/calendar/webhook`; job `meeting.calendar-sync`; the pass that queues marked connections; `disconnect_scope` for the areas that remove members, accounts and spaces.

Not in it: choosing events (MTG-9; rules are inserted with SQL in these tests); the meeting itself after it starts (MTG-5).

## Today in Rust

Nothing. `rpc_meetings2.rs` changes sample bookings at once. `PgJobQueue` has no "keep an existing job" form: write the one statement needed here with `ON CONFLICT (key) DO NOTHING`.

## Tables

- `meeting_calendar_connections`: MTG-7.
- `meeting_calendar_rules`: `connectionId, scope` (`event` or `series`), `targetId`, `botId` null (null = skipped), `eventStartsAt` null, `seriesId` null, `shareTranscript` bool. Key `(connectionId, scope, targetId)`.
- `meeting_calendar_bookings`: `connectionId, eventId, sessionId, startsAt, linked` bool, `configDigest, shareTranscript`. Key `(connectionId, eventId)`; index `sessionId`.
- `meeting_sessions`: a reservation is a row with status `scheduled`, `scheduledFor`, `activeKey` = booking key, no address.
- Rules and bookings go with the connection by cascade. A connection has no foreign key to space or person and `bookings.sessionId` none to the session: a connection outlives both, and a booking can name a session that is gone.
- Trigger `space_members_schedule_calendar_disconnect`: deleting a member row, also by cascade, sets `disconnecting` on that person's connection in the space. It writes a job only where the TS queue exists, never into the Rust queue. Do not set the flag a second time in the code that removes members.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| N1 | One sync per connection: lease `meeting-calendar:<id>` (30 s), whole pass at most 60 s. Every write first asserts the lease in its transaction. | S:321-328 |
| N2 | Row missing: done. | S:329-333 |
| N3 | No calendar id yet: search the provider by the signed reference among calendars made since `createdAt` − 30 s. Found → store it, go on. Not found within 10 minutes of `createdAt` → again in 30 s; later → delete the row, signal, done. | S:628-659 |
| N4 | The connection must end when it is marked `disconnecting`, the person is no active member, the space is being deleted or not enabled, or the provider says it is not connected. `connecting` within 10 minutes → again in 30 s. | S:340-359 |
| N5 | Ending: disconnect at the provider (12 s), then one transaction: read the booked session ids, delete the connection (rules and bookings go by cascade), and settle each of these sessions by N17. Then signal. | S:359-368 |
| N6 | Every pass plans the next refresh: 6-hour grid with a phase from the first 4 bytes of SHA-256 of the connection id, at least 60 s away, key `meeting-calendar:refresh:<id>:<time>`, an existing job is kept. | S:613-626 |
| N7 | Window: events that start after now and within 14 days. Eligible: not cancelled, not declined, in the window, end after start, and a link that MTG-4 P1 accepts. | S:911-935 |
| N8 | Rule for an event: its own `event` rule, else the `series` rule. It is read again from the database for events that have a booking or a chosen bot. | L:7-45; S:384-387 |
| N9 | Booked when the rule names an unarchived bot of the space and the event is eligible. Booking key: `calendar:` + SHA-256 hex of `[spaceId, botId, meeting key, start ISO]`. Two calendars with the same meeting, bot and start share one reservation. | L:17-27; S:388-404 |
| N10 | Settings digest: HMAC-SHA256 (state key), base64url, of `[link address, bot name, start ISO]`. | S:401-403 |
| N11 | Existing booking: its session gone, closed or leaving → N15. Same key, linked, same digest → only the share choice is updated if it differs. Other key → the booking is removed first. | S:405-432 |
| N12 | Reserve: under `meeting-admission:<space>` (15 s), one transaction: both leases asserted, connection locked and not disconnecting, rule still this bot, session with that key locked. Session `leaving` → the event is recorded as skipped. New session only below 20 on the UTC day of the start. Session: `scheduled`, `requestedAt` now, expires 2 h 5 min after the start, with its `expire` job. Booking: not linked yet. | S:699-797 |
| N13 | Then the rule is checked again and the bot is scheduled at the provider with key, start and the MTG-4 request body. | S:445-464 |
| N14 | Then one transaction: session locked; the provider's bot id stored if none; if the connection, session or rule changed meanwhile → wake the other calendars of this session, pass a pending leave on to `meeting.work`, then undo (N15 or N16); else `linked`, settle the owner, and plan a check 2 minutes before the start. | S:475-538 |
| N15 | The provider refuses the event, or the session is closed: the event is recorded as skipped if the rule still names this bot, then N16. A failed undo after a refusal does not stop the other events; its error is raised at the end. | S:465-474, 808-840 |
| N16 | Remove a booking: unschedule at the provider, then delete the row and settle the session. | S:842-855 |
| N17 | Settle a reservation that has not started: no booking left → `ended`, key freed, closed now. Its owner still has a linked booking in a connected calendar of this space → unchanged. Else the first other such person who is an active member becomes the owner, with that booking's share choice. | S:857-903 |
| N18 | Booked events that are no longer in the list: future ones are removed (N16); past ones lose their booking once their session is closed. | S:543-563 |
| N19 | The other change of an event that started during the pass: left alone. | S:396-398 |
| N20 | Digest over visible events, rules and linked bookings; unchanged → no signal. Changed → signal first, then store. | S:661-697 |
| N21 | `event` rules that are over for 7 days (or have no time): at most 10 per pass are looked up (5 s each). Event still exists, not cancelled, later than that → its time is updated; gone → the rule is deleted, if unchanged; lookup failed → kept. | S:572-611 |
| N22 | A direct start writes a job 65 s ahead first, runs the sync in the process, and removes the job on success. Failure → the job moves to now, or by the given delay, or 30 s when another sync runs. | S:951-993 |
| N23 | `disconnect`: no connection → success. Else mark and job in one transaction, then N22; a failure is only logged. | S:231-243 |
| N24 | `disconnect_scope(space?, user?)`: marks all matching connections, **also those the trigger has marked already**, writes the job with key `meeting-calendar:disconnect:<id>` and starts them; the first failure is returned after all were tried. | S:245-282 |
| N25 | Webhook: over 64 KiB 413 "Payload too large."; signature 400 "Invalid signature."; ignored or done 204. | W:167-174 |
| N26 | A change for a known calendar starts N22; when a sync already runs, one job `meeting-calendar:webhook-recheck:<id>` at +30 s replaces the own one. For an unknown calendar the signed reference decides: our waiting connection → N22; ours, but gone → disconnected at the provider; not ours → nothing. | S:288-319, 943-993 |
| N27 | The signal goes to the person's own scope `meeting-calendar:["<space>","<user>"]`, kind `meetingCalendar`. | `calendar-notifications.ts:2-4` |
| N28 | The job waits while the space is paused. No provider configured → again in 60 s. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:462-471` |
| N29 | **Marked connections**: at worker start and then every minute (a named constant), one statement writes a job for each connection with `disconnecting = true`: payload `{connectionId}`, queue name `meeting-calendar:<id>`, key `meeting-calendar:disconnect:<id>`, 65 s ahead by the database clock. These are the values of the trigger, which fills only the TS queue. A job with this key that is waiting or running stays as it is, also its time; only one that has used up its attempts and is not claimed is reset. The pass runs only in a worker that handles `meeting.calendar-sync`. | trigger `schedule_departed_calendar_disconnect` in the base schema; S:245-266 |

## Access

A connection is one person's. `disconnect` touches only the caller's own in the current space. Another person learns of a shared reservation only by becoming its owner (N17), never its calendar.

## Transactions and order

Lock order in every transaction: lease rows, connection, session, bookings. Provider calls happen between transactions. After each provider call the next transaction reads the state again (N14).

## Build steps

1. Pure parts with unit tests: eligibility, rule choice, booking key, digest, refresh time.
2. `meeting_calendar_booking.rs`: reserve, link, remove, settle, skip.
3. `meeting_calendar_sync.rs`: recover, end, pass, prune, publish; `run_now`, `provider_changed`, `disconnect`, `disconnect_scope`.
4. Job handler: payload `{connectionId}`, pause check, N28, retry delay without counting as a failure. Then `queue_marked_connections(pool) -> Result<u64>` (N29) and its loop; an error is logged and the next minute tries again.
5. Webhook and procedure.

## Acceptance tests

`bins/worker/tests/pg_meeting_calendar_sync.rs`, calendar emulator with a controllable clock; also every case of `packages/adapters/src/meetings/calendar/calendar-service.postgres.test.ts`.

1. A rule for one event and one for a series: reservations, bookings linked, jobs. A second pass changes nothing and sends no signal. (N8-N14, N20)
2. Time, link and bot name change. (N10, N11) 3. Event removed, declined, moved beyond 14 days. (N7, N18)
4. Two people, same meeting and bot: one session; the owner disconnects → the other becomes owner with their own share choice; both gone → ended. (N9, N17)
5. The person leaves the space, is deactivated, the space is deleted or switched off. (N4, N5)
6. The rule changes while the provider schedules; the session is told to leave at that moment. (N13, N14)
7. The provider refuses one event: skipped, others are booked. (N15) 8. Day limit reached: booked after a place is free. (N12)
9. Lost answer at sign-in: found by reference; never found; found after 10 minutes by webhook. (N3, N26)
10. Two syncs at once; the lease is lost in the middle: no write after that. (N1)
11. Webhook: each status; a reference with a changed signature does nothing. (N25, N26)
12. `disconnect` by another member changes nothing; signed out and former member refused. After `restart()` the state is unchanged.
13. Old rules. (N21) 14. Paused space, no provider. (N28)
15. A member row is deleted: the connection is marked by the trigger and no Rust job exists; `disconnect_scope` then writes the job and ends it at the provider. The same after the space and after the person are deleted: the connection is still there, and goes. (N5, N24)
16. A member row is deleted and nobody calls `disconnect_scope`. One pass: exactly one job with key, queue name and payload of N29, due in 65 s. A second pass, and two passes at once from two workers: still one job with the same time. When it is due, the provider is told and the row is gone; the next pass writes nothing. (N5, N29)
17. Passes while that job is claimed, while it waits for a retry, and after its attempts are used up: unchanged, unchanged, reset. A connection that is not marked gets no job. `disconnect_scope` after a pass: one job with this key. (N24, N29)

## Traps

- A reservation has `meetingUrl` null. Changing its owner therefore needs no new seal; keep it so, because sealed values are bound to the owner.
- Digest and key need the exact JSON text of TS: no spaces, ISO time with milliseconds and `Z`.
- `localeCompare` sorts the events in N20. The digest is only compared with our own; a different order costs one signal after a change of servers.
- N29 and N24 share one key on purpose. A plain `ON CONFLICT (key) DO NOTHING` is not enough for N29: the queue keeps jobs without attempts left, and the connection would stay marked for ever. `ENQUEUE_JOB_SQL` is wrong too: every pass would move the time 65 s ahead, so the job would never be due.
- A user's own `disconnect` (N23) also marks the row, so N29 may add a job beside that one. Queue name and lease keep them apart; the later one ends with N2.
- N18: a past booking with an open session must stay, its session still needs the owner.

## Open points

- None. The packages that remove members still call `disconnect_scope` after their commit, so that the calendar ends at once; N29 is the safety net for every other way a membership goes.
