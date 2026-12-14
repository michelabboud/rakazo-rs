# CON-25 · Calendars of connected accounts (Google, Outlook)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-20 (proxy, account list, errors), MTG-10 (trait `ConnectedCalendars` and its types) |
| Grade | B |
| Size | about 700 new lines without tests, plus a table of 140 time zones |
| Files you may create or edit | `crates/adapters/src/apps/composio/{calendar,calendar_google,calendar_outlook,windows_zones}.rs`, `crates/adapters/tests/composio_calendar.rs` |
| Shared lines | `crates/adapters/src/apps/composio/mod.rs` |

## Scope

Implements the trait of MTG-10 for accounts `googlecalendar` and `outlook`: list calendars, list events, create an event. MTG-10 owns tools, approval and storage.

## Behaviour

`K` = packages/adapters/src/providers/integration/composio/calendar.ts.

| Id | Rule | TS |
|---|---|---|
| A1 | Only with an own ref that is active for the account's owner; else `unavailable`. | K:138-155; composio-connector.ts:288-298 |
| A2 | The calendar's `source` must be `connected` and its account this connection, else `unavailable`. | K:180-185 |
| A3 | An outage → `uncertain` if a POST was sent, else `unavailable`; other errors go up; caller gone → its error. | K:151-169 |
| A4 | Answers of the provider are checked against the used fields; a wrong shape is an error. | K:31-70 |
| P1 | A calendar id that is `.`, `..` or contains `/` or `\` → `unavailable`; else percent-encoded. Google also refuses `primary`. | K:83-87, 221-222, 406-407 |
| P2 | Refusals: write and status below 400, 408 or 5xx → `uncertain`; limit → `unavailable`; 401, 403 → `denied`; else `unavailable`. Detail = provider's message (cleaned, 400 characters, ending with a sign) + the hint of CON-21 P9; none for a plain `unavailable`. | K:97-123 |
| P3 | Read-only calendar → `denied` with `This calendar is read-only for the account; choose one it can edit.` | K:125-128 |
| G1 | Calendars: 200, name = own name, else name; writable = `owner` or `writer`; `truncated` if there is a next page. | K:201-219 |
| G2 | Events: window, single events, not deleted, by start, 100; whole days by `date`, zone from the event or, for whole days, the calendar; repetition with its original start. | K:224-260 |
| G3 | Create: the calendar is read first; other id → `denied`; then POST with the id = SHA-256 hex of the write key, and the same value as private property. 409 → read that event. It counts as saved only if id and property are ours, else `uncertain`. | K:174-188, 261-309 |
| O1 | Calendars: 200, writable = `canEdit`. | K:389-404 |
| O2 | Events: header `Prefer: outlook.timezone="UTC"`; an answer in another zone is an error; cancelled ones left out; Windows zone names become IANA names; whole days as a date in the event's zone, unknown zone → the instant. | K:329-338, 355-359, 409-452 |
| O3 | Create: local time + zone. A local time that exists twice → `unsupported` before anything is sent. `transactionId` = the hash of the write key. | K:340-353, 453-488 |
| O4 | Repetition: pattern, range, weekday of the first day. | K:361-380 |

## Access, transactions

The caller has checked the person; this package checks the account again (A1). No database.

## Build steps

1. Zones (copy the table of `windows-zones.ts` with its source line). 2. Google. 3. Outlook with `jiff`.

## Acceptance tests

1. Same write key twice with 409 → one event, `ok`; foreign event with that id → `uncertain`. (G3)
2. POST without an answer → `uncertain`; GET without an answer → `unavailable`. (A3)
3. Outlook in the repeated hour in autumn; the missing hour in spring; whole days. (O2, O3)
4. Ids `..`, `a/b`, `primary`. (P1)
5. 403 with a message and a known code. (P2)
6. `W. Europe Standard Time`, an unknown zone. (O2)

## Traps

- Whole-day ends are exclusive at both providers.
- Never retry a create here; the same write key does it safely from outside.

## Open points

- If MTG-10 has not run, define the trait exactly as its file describes and note it in the report.
