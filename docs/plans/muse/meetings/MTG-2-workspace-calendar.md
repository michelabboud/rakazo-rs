# MTG-2 · The calendar of a space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (space signal), MEM-2 (`ensure_system`, sealing and reading of collection records); the pages area (PAG) for the shared `artifacts` contract and the fallback store of the artifacts router: change neither here, and do not run at the same time as a package that does |
| Grade | **A** |
| Size | 4 procedures; about 800 new lines |
| Files you may create or edit | create `crates/db/src/workspace_calendar.rs`, `crates/core/src/calendar_occurrences.rs`, `bins/api/src/rpc_calendar_pg.rs`, `bins/api/tests/pg_calendar_acceptance.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod workspace_calendar;` · `crates/core/src/lib.rs`: `pub mod calendar_occurrences;` · `bins/api/src/lib.rs`: `mod rpc_calendar_pg;` · `bins/api/src/app.rs`: the pool and key ring for the mount below · `pg_procedures.rs`: the four names |
| Mount | `createEntry`, `updateEntry`, `deleteEntry` in `bins/api/src/rpc_meetings2.rs`; `range` in `bins/api/src/rpc_registry_fill.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**C** = `packages/db/src/artifacts/calendar.ts`, **K** = `packages/contracts/src/artifacts/calendar.ts`, **O** = `packages/core/src/calendar/occurrences.ts`.

## Scope

`calendar/range`, `calendar/createEntry`, `calendar/updateEntry`, `calendar/deleteEntry`.

Not in it: the bot tool `workspace_calendar` (`packages/adapters/src/runs/tools/run-tools-collections.ts:206-263`, MTG-19; it calls this repository with a bot actor); meeting calendar sync (MTG-8); the owner's phone and connected calendars (MTG-10).

## Today in Rust

`bins/api/src/rpc_meetings2.rs` answers the three writes from `Meetings2Store`; `bins/api/src/rpc_registry_fill.rs:1554` answers `range` from its own sample data. The contract types are in `rakazo_contracts::artifacts` (`CalendarEntry`, `CalendarEntrySource`, `CalendarEntryStatus`, `CreateCalendarEntryInput`, `UpdateCalendarEntryInput`, `DeleteCalendarEntryInput`). Reuse `rakazo_core::routines::schedule::{is_one_shot_routine_crons, next_cron_date}` and the visibility condition of `crates/db/src/routines.rs` (`visible_where`).

## Tables

- `collections` and `collection_records`: see MEM-2. Entries of the calendar are records of the collection with `kind = 'calendar'`. `collection_records.values` is sealed and has search tokens.
- `routines` (read): `id, spaceId, botId, name, crons text[], timezone, active, nextRunAt, endsAt, createdAt, memberUserId`.
- `meeting_sessions` (read): `id, spaceId, userId, botId, platform, status, scheduledFor, closedAt`.
- `meeting_calendar_bookings` (read): `connectionId, eventId, sessionId, startsAt`; `meeting_calendar_connections`: `id, spaceId, userId`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| R1 | Every procedure needs the lab "calendar", of the deployment or of the signed-in user; else 403 `FORBIDDEN` "Calendar is not enabled for this account". | `apps/api/src/routes/context.ts:738-744` |
| R2 | Then the caller must be a member of the space: 403 "Not a member of this Space". | `apps/api/src/content/calendar.ts:18-24` |
| R3 | `range`: end not after start → 400 "Calendar range end must be after start"; longer than 186 days → 400 "Calendar range must be at most 186 days". The contract refuses the same inputs first ("Calendar range must be positive and at most 186 days", in the form of an input error); these messages are for other callers of the repository. | C:331-337; K:29-41 |
| R4 | Records: unarchived, in an unarchived collection that is shared or the caller's own, of **any** kind, with `startsAt` before the end; and (`endsAt` after the start, or no `endsAt` and `startsAt` at or after the start). | C:115-128 |
| R5 | Records are read in pages of 250 by `startsAt`, `id`, at most 2,000 in total; reading stops at 500 kept entries. | C:107-156 |
| R6 | A record entry: id `rec:<id>`, source `collection`, title by the collection's title rule (MEM-2 C29), `status` only if `values.status` is a known status, `notes` only if a non-blank string, `editable` only for the calendar collection. | C:65-97 |
| R7 | Cancelled entries are left out unless `includeCancelled`. This applies to records and meetings. | C:150, 265 |
| R8 | Routines: active, with at least one cron, visible to the caller by the routine rule, at most 200, then projected by R9; all occurrences are sorted by time and cut at 500. Id `routine:<routineId>:<ISO time>`, source `routine`, title = name, not editable. | C:163-214 |
| R9 | Projection: crons trimmed, empty ones dropped. One-shot crons give `nextRunAt` if it lies in the range and not after `endsAt`. Otherwise every cron must have a single number as minute and as hour, else the routine shows nothing. | O:58-72 |
| R10 | Recurring: in the routine's time zone (an unknown zone counts as UTC), from the later of range start and `createdAt`, up to the range end and including `endsAt`. At most 400 per routine. Two different times on one local day across the crons → the routine shows nothing. A cron that cannot be read is skipped. | O:74-119 |
| R11 | Meetings: the caller's own sessions in the space with `scheduledFor` in the range and a status other than `pending`, `reserved`; 200 by `scheduledFor`. Id `meeting:<id>`, title `Meeting (<platform>)`, end = `closedAt`. | C:222-239, 262-283 |
| R12 | Meeting status: ended, closed, processing, ready → `done`; failed → `cancelled`; others → `planned`. | C:52-58 |
| R13 | Bookings of the caller's calendar connection in this space, 200 by `startsAt`, unless their session is already in the answer. Id `booking:<connection>:<event>`, source `meeting_booking`, title "Scheduled meeting", `planned`. | C:240-256, 285-303 |
| R14 | All entries together: by start, all-day before timed, then by title in locale order. | C:316-321 |
| R15 | `createEntry`: title trimmed 1 to 200, notes at most 4,000. End before start → 400 "End time must be after start time"; equal is allowed. | K:44-62; C:362-364 |
| R16 | The calendar collection is found or created (name "Calendar", icon `calendar`, kind `calendar`, shared, the default fields and views); an archived one comes back. | C:366-373; `packages/db/src/artifacts/collections.ts:44-62, 440-495` |
| R17 | Values: `title`, `status` (default `planned`), `notes` only when not empty; `allDay` default false; `createdByUserId` the caller. | C:375-392 |
| R18 | `updateEntry` and `deleteEntry` find an unarchived record in a visible, unarchived collection of the space, else 404 "Calendar entry not found". Its collection must be of kind `calendar`: 400 "Only calendar entries can be edited from the calendar" / "Only calendar entries can be deleted from the calendar". | C:408-428, 472-490 |
| R19 | Update: only given fields change; `endsAt: null` clears it; a record without a start needs one: 400 "Calendar entry requires a start time"; the end is checked against the merged start. Other values of the record stay. | C:430-456 |
| R20 | Delete archives the record. It stays in the collection. | C:492-495 |
| R21 | After each commit the signal `collections` goes to the space. | C:394, 458, 496 |

## Access

All members may create and change entries of the shared calendar. A private record or collection of another member answers as unknown. The repository takes the `CollectionActor` of MEM-2; with `private_writes_only` a shared entry answers 403 "Private chats can only modify private calendar entries" (C:423-425, 485-487), and with `space_only` the meetings source is empty and only shared routines count (C:41-48, 220). The four procedures pass neither flag.

## Transactions and order

- Create: `ensure_system` in its own transaction (as TS), then seal and insert in one. The space key is fetched before the transaction.
- Update: one transaction; record row `FOR UPDATE`, open, merge, check, seal with new search tokens, update. TS reads without a lock; the lock keeps two edits of different fields.
- Delete: update with `"archivedAt" IS NULL` in the condition.
- `range` uses one read-only connection, three queries. No write.

## Build steps

1. `crates/core/src/calendar_occurrences.rs`: `pub fn calendar_occurrences(routine: &CalendarRoutine, from_ms: i64, to_ms: i64, max: usize) -> Vec<i64>`, pure, with unit tests.
2. `crates/db/src/workspace_calendar.rs`: `WorkspaceCalendar { pool, keys }` with `range`, `create`, `update`, `delete`; error enum with one variant per message above.
   `create` takes an optional record id and the creating bot: MTG-19 needs both. An existing record with that id in the same space is returned unchanged.
3. `rpc_calendar_pg.rs`: lab check, membership, contract parse, dispatch, signal.
4. Mount, allow list. Check: the four answer in PostgreSQL mode without `Meetings2Store` and without the sample data of `rpc_registry_fill.rs`.

## Acceptance tests

`bins/api/tests/pg_calendar_acceptance.rs`.

1. Create, then range: the entry is there with `editable: true`; the same after `restart()`; the stored values are sealed. (R6, R15-R17)
2. Create with the calendar collection archived: it is visible again and there is still one. Two creates at once on an empty space: one collection, two records. (R16)
3. Boundaries: an entry that ends exactly at the range start is absent, one that starts there is present; one over the whole range is present; one that starts at the end is absent. (R4)
4. A record of another collection with a start appears with `editable: false`; editing and deleting it give R18's two messages.
5. Range 186 days works, 186 days and one millisecond does not, end = start does not. (R3)
6. Cancelled record and failed meeting: absent, present with `includeCancelled`. (R7, R12)
7. Routines: daily at 9 in a zone with a clock change keeps its local hour; `0 9 * * *` with `0 17 * * *` is absent; hourly is absent; one-shot uses `nextRunAt`; another member's private routine is absent. (R8-R10)
8. A booking with its session in range is one entry; without it the booking is. Another member's session and booking are absent. (R11, R13)
9. Order: all-day first at the same start. (R14)
10. Update only the notes: title and other values stay; `endsAt: null` clears; end before the stored start is refused. (R19)
11. Delete twice: second gives 404. (R18, R20)
12. Other space, outsider, former member, signed out, lab off: refused, rows unchanged. (R1, R2)
13. A row whose values cannot be opened: the call fails with a server error, not with an empty title. (00-common)

## Traps

- The vector for R10 is `packages/core/src/calendar/occurrences.ts`; the day key is the local day, so compare local dates, not UTC dates.
- `localeCompare` is not byte order. Compare case-insensitively first, as the existing Rust sorting helpers do, and report the difference for accented titles.
- `merged` keeps the order of the sources for equal keys (the sort is stable): records, routines, meetings.
- The answer contains every field, with `null` where empty. No field is left out.

## Open points

- TS accepts extra calendar sources as a parameter; nothing passes one in the API. Not ported.
