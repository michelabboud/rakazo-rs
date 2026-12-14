# MTG-9 · Upcoming calendar meetings and who joins them

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-8 (rules, bookings, `run_now`, eligibility, rule choice) |
| Grade | **B** |
| Size | 4 procedures; about 450 new lines |
| Files you may create or edit | create `crates/db/src/meeting_calendar_selection.rs`, `bins/api/tests/pg_meeting_calendar_upcoming.rs`; edit `bins/api/src/rpc_meeting_calendar_pg.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod meeting_calendar_selection;` · `pg_procedures.rs`: `meetingCalendar/upcoming`, `meetingCalendar/select`, `meetingCalendar/skip`, `meetingCalendar/removeSeries` |
| Mount | The four paths are in `bins/api/src/rpc_meetings2.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**S** = `packages/adapters/src/meetings/calendar/calendar-service.ts`, **W** = `apps/api/src/meetings/calendar/calendar-routes.ts`, **L** = `packages/adapters/src/meetings/calendar/calendar-rules.ts`.

## Scope

`meetingCalendar/upcoming`, `select`, `skip`, `removeSeries`.

Not in it: booking itself (MTG-8). After these calls a sync is started; the caller does not wait for its success.

## Today in Rust

`bins/api/src/rpc_meetings2.rs` `upcoming`, `select`, `skip`, `remove_series` on sample events. The output shapes there match the contract; the rules do not (they book at once).

## Tables

`meeting_calendar_connections`, `_rules`, `_bookings` (MTG-8), `meeting_sessions` for the count per day (MTG-5).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| U1 | All four check the bot first (general "get bot" rule and its error). | W:51-92 |
| U2 | `upcoming` without a provider, or in a space that is not enabled: `{available:false, connected:false, calendarLabel:"", events:[]}`. The other three: 404 "Calendar scheduling is unavailable." without a provider, 403 "Calendar scheduling is unavailable in this Space." when not enabled. | W:39-56, 73-92; S:80-84, 171 |
| U3 | `connected` = calendar id present and not disconnecting; `connecting` = no calendar id and not disconnecting; `disconnecting` = the flag. No connection: all three false. `calendarLabel` is the provider's name. | S:86-94 |
| U4 | Not connected: no events and no call to the provider. | S:95-96 |
| U5 | Events of the next 14 days, read live within 15 s; a provider failure fails the call. Only eligible events (MTG-8 N7). | S:98-112 |
| U6 | `selection`: no rule `none`; rule without bot `skipped`; another bot `another_bot`; else `once` for an event rule, `series` for a series rule. An event rule wins over a series rule. | S:113-122; L:7-15 |
| U7 | `scheduled` = a **linked** booking exists. `recurring` = the event has a series id. `platform` from the link. Times in ms UTC. Sorted by start. | S:99-105, 123-134 |
| U8 | `quotaReached` only for events chosen for this bot (`once`, `series`) and not scheduled, when the space already has 20 meetings on that UTC day. The count covers everyone in the space, not only the caller. | S:135-160 |
| U9 | `select`, `skip`, `removeSeries` need a connected calendar: 409 "Connect a calendar first.". | S:173-176 |
| U10 | The event is read from the provider within 10 s and must belong to this calendar and be eligible: 404 "This calendar meeting is no longer available.". | S:177-180 |
| U11 | `select` writes an event rule or, with scope `series`, a series rule. Series without a series id: 400 "This meeting does not repeat.". | S:181-183; W:73-83 |
| U12 | The rule row is replaced as a whole: bot, share choice, and for an event its start and series id. `skip` stores no bot and no sharing. | S:202-218 |
| U13 | Choosing a series also deletes the event rule of the event it was chosen from. | S:219-224 |
| U14 | `removeSeries` deletes the rules of **this bot** only: the series rule and the event rules of that series. Rules for another bot and skipped events stay. | S:191-201 |
| U15 | The connection row is locked and must not be disconnecting: 409 "This calendar is disconnecting.". The change and the sync job (+65 s) are one transaction. | S:185-190, 226-227 |
| U16 | Then the sync starts at once; its failure is only logged, the answer is still success. | S:228 |

## Access

Only the caller's own connection in the current space. Another member's calendar, rules and event names never appear; of other members' meetings only the number per day is used (U8).

## Transactions and order

Provider call first, then one short transaction: connection `FOR UPDATE`, rules, job, commit, then start the sync. `upcoming` holds no transaction during the provider call.

## Build steps

1. `meeting_calendar_selection.rs`: `upcoming(...)` and `update_selection(..., action)`; use MTG-8's `matching_rule` and `eligible_link`.
2. Handlers with the contract types of `rakazo_contracts::meetings`.

## Acceptance tests

1. Not configured, not enabled, not connected, connecting, disconnecting: exact answers, no provider call. (U2-U4)
2. Two bots, one event, one series, one skipped occurrence of it: every `selection` value, seen from both bots. (U6)
3. Select once, select the series from a skipped occurrence, skip, remove the series: rows after each step and after `restart()`. (U11-U14)
4. Ineligible events (declined, cancelled, no meeting link, after 14 days) are absent and cannot be selected. (U5, U10)
5. `quotaReached` with 20 meetings on one day, booked by another member; not for an unselected event. (U8)
6. The calendar starts disconnecting between the event lookup and the write: 409, no rule. (U15)
7. The provider fails during the sync: the answer is success, rule and job are stored. (U16)
8. Another member, another space, an archived bot, a former member, signed out: refused or empty, never data of the first person.
9. Two `select` calls for two bots at once: exactly one rule row for the event. (U12)

## Traps

- An unlinked booking is not "scheduled"; showing it would promise a bot that may not come.
- Sort after collecting all pages. Two events at the same time keep the provider's order.

## Open points

None.
