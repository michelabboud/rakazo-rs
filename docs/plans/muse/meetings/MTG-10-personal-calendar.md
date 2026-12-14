# MTG-10 · Calendars and reminders on the person's phone

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 (tool registry and run context), MEM-1 (`space_changes`); TOOL-5 for the three writing tools (until then they stay refused) |
| Grade | **C** (a bot reads and writes a person's private calendar). Cases 1-9 are written by Ari or Opus before the run; deep review |
| Size | 3 procedures, 6 bot tools, 1 periodic deletion; about 1,150 new lines |
| Files you may create or edit | create `crates/contracts/src/personal_calendar_rules.rs` (checks), `crates/db/src/native_calendar.rs`, `crates/db/src/native_calendar_scope.sql`, `bins/api/src/rpc_native_calendar_pg.rs`, `bins/worker/src/run_tools/personal_calendar.rs`, `bins/api/tests/pg_native_calendar.rs`, `bins/worker/tests/pg_personal_calendar_tools.rs` |
| Shared lines | `lib.rs` of contracts, db, api: one module line each · `pg_procedures.rs`: `threads/nativeCalendarPending`, `threads/nativeCalendarClaim`, `threads/nativeCalendarResult` · `bins/worker/src/run_tools/mod.rs` between the area comments: `personal_calendar::register` · `bins/api/src/store_pg.rs`: the two columns of P2 in the message insert of a chat send · the worker's periodic loop in `main.rs`: one call of `native_calendar::prune` per minute |
| Mount | The three paths are in `bins/api/src/rpc_threads2.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**N** = `packages/adapters/src/personal-calendar/native-calendar.ts`, **H** = `packages/adapters/src/personal-calendar/run-calendar-tool.ts`, **P** = `packages/contracts/src/personal-calendar/personal-calendar.ts`, **D** = `packages/adapters/src/personal-calendar/personal-calendar.tool-definition.ts`.

## Scope

The three procedures; tools `list_calendars`, `list_calendar_events`, `create_calendar_event`, `list_reminders`, `create_reminder`, `complete_reminder` for `source: "device"`; deletion of old requests.

Not in it: calendars of connected accounts (`source: "connected"`). Their provider (`packages/adapters/src/providers/integration/composio/calendar.ts`) belongs to the connections area. This package defines `trait ConnectedCalendars` (one method, see H:11-86) and answers `unavailable` while none is registered.

## Today in Rust

- `bins/api/src/rpc_threads2.rs` `native_calendar_pending`, `native_calendar_claim`, `native_calendar_result`: from memory, keyed by the plain device key. `ActorContext.native_session_id` in `bins/api/src/auth_guard.rs` is set only for the phone app.
- The message insert in `bins/api/src/store_pg.rs` (`INSERT_MESSAGE_SQL`) leaves `nativeCalendarSessionId` and `nativeCalendarDeviceDigest` empty; without them no request can be made.
- Reuse `rakazo_adapters::tools_executor::approval_effect_key`.

## Tables

`native_calendar_requests`: `id, runId, spaceId, userId, sessionId, deviceDigest, status` (`pending`, `claimed`, `finished`), `operation` jsonb null, `result` jsonb null, `expiresAt`. `operation` and `result` are sealed JSON with no plain key, owner = `userId` (`packages/db/src/encryption/content-encryption.ts:91-99`).
A request goes by cascade with its run and its person; `sessionId` and `spaceId` have no foreign key, so an ended session is found only by the check of P4 and P13.
Read: `runs, messages, steering_messages, threads, bots, spaces, space_members, organization members, session`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| P1 | Device digest = SHA-256 hex of the device key (a v4 UUID). The key itself is never stored. | N:31-32; P:169 |
| P2 | A chat message sent from the phone app with a device key stores the session id and the digest; from anywhere else, or without a key, both stay null. | `apps/api/src/threads/thread-send.ts:58-78` |
| P3 | **Private run**: the person's own run, `running`, with a live lease, trigger `user`, no routine, not delegated, in their own one-to-one chat with their own unarchived bot, not a helper, a group or an outside conversation; the space is not being deleted; the person is the only member of the space **and** of its organization. | N:56-80 |
| P4 | **Own source**: P3, and the run's message was written by this person from this session and device, and every message added to the run meanwhile also came from this session and device. | N:82-106 |
| P5 | Without the phone app's session: pending `[]`, claim `null`, result `{accepted:false}`. | `apps/api/src/routes/threads.ts:91-103, 306-323` |
| P6 | Pending: requests of this space, person, session and device with status `pending`, unexpired, whose run meets P4 and belongs to the given bot; soonest expiry first, at most 8. A row that cannot be read is left out and reported by id. | N:140-161 |
| P7 | A request carries `id, runId, threadId, remainingMs` (0 to 90,000) and the operation. | N:118-138 |
| P8 | Claim: P4 again, also for the named thread and run. One update `pending → claimed`; only the call that changed the row gets the request, every other gets `null`. | N:108-116, 163-173 |
| P9 | Result: only for a claimed, unexpired request under P4. An `ok` answer must have the result shape of its action and concern exactly the calendar, list or reminder that was asked for; otherwise `accepted:false` and the row is unchanged. | N:175-189, 203-253; P:121-148 |
| P10 | Then one update: `finished`, operation set to null, result stored; signal `nativeCalendar` to the scope; `accepted:true`. | N:190-201 |
| P11 | Signal scope: `native-calendar:` + SHA-256 hex of the JSON `[space, person, session]`. | N:50-54 |
| P12 | The tool: arguments by the schemas of P; first error text, or "Invalid calendar request.". The run has received a message from outside → unavailable. | H:106-112; P:1-118 |
| P13 | A request needs P3, a source message with a session id and digest, and that session still alive. Else unavailable. | N:270-301 |
| P14 | Request id: a random UUID for reading; for a write the effect key of run, action and arguments, with all instants in UTC with milliseconds. So the same write in the same run is one request. | N:255-261, 302-304; `packages/adapters/src/personal-calendar/calendar-write-key.ts:5-32` |
| P15 | In one transaction: run lease, P4, then the existing row of the same session and device, or a new one, `pending`, 90 s. A row of another session or device → unavailable. | N:305-333; P:171 |
| P16 | Signal, then wait for the result until the expiry or the end of the run. A finished row answers at once, also from an earlier attempt. | N:335-363 |
| P17 | Time over: `expired`; for a write that the phone had claimed: `uncertain`. | N:346-347, 364-369 |
| P18 | Texts to the model: the six sentences of H:92-101, the phone's own detail (at most 1,000 characters) appended. | H:90-104; P:153-161 |
| P19 | Reminders with a connected source do not exist; `list_calendars` and the two event tools with `connected` go to the trait. | H:125-131 |
| P20 | Names, descriptions and input schemas as in D; `list_*` are read only. The three others write one effect row each and need the owner's approval (`crates/core/src/approvals.rs` lists them already); until TOOL-5 is in main TOOL-1 refuses them, and cases 1 and 7 use an approved effect row. | D:5-27; `packages/core/src/runs/action-approval.ts:84-87` |
| P21 | Deletion each minute: expired requests whose run is completed, failed or cancelled, at most 1,000. A running turn keeps its write record. | N:36-48 |

## Access

The whole protection is P3 and P4. Both are **one** SQL text in `native_calendar_scope.sql`, used by request, pending, claim and result, so that they cannot differ. "Not allowed" always looks like "nothing there".

## Transactions and order

- P8 and P10 are single updates with the full condition in `WHERE`; the seal of the result is made before.
- P15 locks the run first. The signal goes out after the commit. While waiting no transaction and no pool connection is held; listen on the shared realtime connection of the worker, and read the row once **after** the subscription is active.

## Build steps

1. `personal_calendar_rules.rs`: every limit of P:1-118 (range at most 31 days, zones, end after start, all-day end exclusive) and the target match P9 as pure functions.
2. `native_calendar_scope.sql` and `native_calendar.rs`: `pending`, `claim`, `finish`, `request`, `prune`.
3. P2 in the chat send. 4. Handlers. 5. `run_tools/personal_calendar.rs`, `ToolOrder::Sequential` for the three writes.

## Acceptance tests

1. Full way: message from the phone, tool call, pending, claim, result, text to the model. (P2, P6-P10, P15, P16)
2. Each single condition of P3 broken (14 cases): request unavailable, and an existing request no longer pending, claimable or accepted.
3. A second session, a second device of the same person, another member, an ended session: nothing visible. (P4, P13)
4. A message from the browser joins the run: the pending request disappears. (P4)
5. Two claims at once: exactly one request. (P8) Result without claim, twice, after expiry: not accepted. (P9)
6. Results for another calendar, another list, another reminder, with a wrong shape. (P9)
7. The same write twice, and again after `restart()` of the worker in the middle: one row; a saved event is not asked for again. (P14-P16)
8. Expiry before and after the claim, for reading and writing. (P17)
9. Space with a second member, organization with a second member. (P3)
10. Operation and result are unreadable in the raw row; after the result the operation is null. (P10)
11. Every limit of the arguments. (P12) 12. Deletion keeps rows of running and waiting turns. (P21)
13. Signed out: 401; signed in from the browser: the answers of P5.

## Traps

- Case 2: a chat belongs to exactly one of bot, group, outside conversation, helper or private member (check `threads_owner_chk`). Build each case as a valid row of its kind, not by adding a second owner.
- P3 says "every member is this person", not "this person is a member".
- A phone that answers before the tool listens must still be heard: read after subscribing.
- The TS file compares times with the server clock. Use one clock for the insert and the comparisons: the database's.

## Open points

- The columns of P2 are written by the chat send, which is already connected. If the send code is being changed by another run at the same time, the coordinator decides the order.
