# MSG-24 · The stream of signals into open apps

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 (topic names of roster, organization and space signals) |
| Grade | **B** (one shared connection, many listeners). Deep review after the run |
| Size | 1 streaming procedure and the shared listener; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/realtime.rs`, `bins/api/src/notifications_stream.rs`, `crates/db/tests/pg_realtime.rs`, `bins/api/tests/pg_notifications_stream.rs`; edit `bins/api/src/threads_stream/pg.rs` (use the shared listener), `bins/api/src/rpc_mail2.rs` (the route at 2327 only in memory mode) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod realtime;` · `bins/api/src/lib.rs`: `mod notifications_stream;` and mounting the route in PostgreSQL mode · `bins/api/src/pg_procedures.rs`: `notifications/subscribe` |

**A** = `apps/api/src/routes/account.ts`. **F** = `packages/adapters/src/notifications/realtime.ts`.

## Scope

1. One listener per process for `rakazo_events` that serves any topic.
2. `notifications/subscribe`: the stream that tells an open app what to read again, and carries chat alerts. This is also what the browser turns into its own notifications; there is no web push service.

Not in it: publishing the signals (ORG-1, MEM-1 and each area; the chat alert by TOOL-8 and MSG-22); `notifications/subscribeCalls` (MTG-14, which uses the same listener); `threads/subscribe` (works; only its listener is replaced).

## Today in Rust

- `bins/api/src/rpc_mail2.rs:2413` answers `notifications/subscribe` with three fixed frames and ends. Not a live stream.
- `bins/api/src/threads_stream/pg.rs` opens its own LISTEN connection and looks only at topics that begin with `thread:`.
- Reuse from `bins/api/src/threads_stream.rs`: `HEARTBEAT_MS` (20 s), `SESSION_RECHECK_MS` (10 s), `StillAuthorized`, and the frame envelope `{"json": …}`. Output types: `rakazo_contracts` `NotificationSubscribeEvent`, `NotificationSubscribeKind`; `rakazo_contracts::spaces::SpaceChangeKind`.

## Tables

Read only: `space_members`, `threads` (`spaceId`, `helperBotId`, `memberUserId`).

## What the database does itself
- `space_members` rows disappear by cascade when a member leaves the organization, without any code of this package: check membership against the table, as the rules say, and do not rely on a signal for it.

## Behaviour

### The listener

| Id | Rule | TS file:line |
|---|---|---|
| Z1 | Channel `rakazo_events`; message `{"topic": string, "payload": string}`. Anything else is ignored silently. | F:145-156 |
| Z2 | One connection per process, opened with the first subscriber, for all topics. Subscribing answers at once and does not wait for the connection. | F:78-93, 109-118 |
| Z3 | Lost connection: again after 250 ms, doubled each time up to 10 s, times a random factor 0.75 to 1.25; reset after a success. No subscriber: no new attempt. | F:174-195 |
| Z4 | After every (re)connection each subscriber gets one message with an empty payload for its topic: something may have been missed. | F:133-137, 158-162 |
| Z5 | A slow or broken subscriber never holds up another. Publishing: the JSON must be at most 7,900 bytes, else `Realtime signal exceeds the PostgreSQL NOTIFY payload limit`. | F:70-76, 164-172 |

### The stream

| Id | Rule | TS file:line |
|---|---|---|
| Z6 | For a signed-in person, for the space of the request. Frames: `{"type":"heartbeat"}`, `{"type":"roster"}`, `{"type":"organizations"}`, `{"type":"<kind>"}` for a space change, `{"type":"alert","alert":{…}}`. | A:494-608 |
| Z7 | Heartbeat and session check as in `threads/subscribe`: the session is checked again when the last good check is older than 10 s; if it ended, the stream ends. | `threads_stream.rs` (Rust); A:584 |
| Z8 | **Alerts**: topic `chat-alerts:<userId>`. Payload must parse as the chat alert (`kind`, `title`, `body`, `spaceId`, `botId`, `threadId`, optional `groupId`, `externalConversationId`); only alerts of this space pass. A reader that is behind keeps the newest 20. Nothing is replayed. | `packages/db/src/threads/chat-alerts.ts:12-69`; `packages/contracts/src/threads/thread.ts:9-19` |
| Z9 | **Roster**: topics `roster-user:<userId>`, `roster-space:<id>` for each space of the person, and `thread:<id>` for each thread of these spaces that is no helper thread and is either shared or the person's own private chat. One signal at once at the start, then one per change, at most one every 10 s; a burst becomes one. After each wake, and every 60 s without one, the topic list is read again; a failed re-read keeps the old list. | `packages/db/src/bots/roster-changes.ts:15-17, 48-122` |
| Z10 | **Organizations**: topic `organization-changes:<userId>`. One signal at the start, then one per change, bursts become one. | `packages/db/src/spaces/organization-changes.ts:48-74` |
| Z11 | **Space changes**, topic `space-changes:<scope>`, payload = kind. At the start every kind the scope may deliver is sent once. An empty payload means every kind. An unknown kind is ignored. Several of one kind before the reader asks again become one. | `packages/db/src/spaces/space-changes.ts:38-71` |
| Z12 | Scopes and what each may deliver — see the table below. A kind outside its scope's list is dropped. | A:516-566 |
| Z13 | If reading a source fails (for instance the first topic list of Z9), the other sources go on for 30 s, then the stream ends and the app reconnects. A failed alert subscription ends it at once. | A:105, 509-514, 546-570 |
| Z14 | The client goes away: all subscriptions are removed. | F:85-92 |

Scopes of Z12:

| Scope | Delivers | Only if |
|---|---|---|
| `<spaceId>` | every kind except `meetingCalendar`, `nativeCalendar`, `deviceWork`, `pages`, `deploymentModel`, `botTemplates`, `preferences`, `vault` | always |
| `meeting-calendar:["<spaceId>","<userId>"]` (JSON without spaces) | `meetingCalendar` | calendar for meetings is configured |
| `native-calendar:<hex SHA-256 of JSON [spaceId,userId,sessionId]>` | `nativeCalendar` | the request has a native session |
| `device-work:<userId>` | `deviceWork` | the request has a native session |
| `pages:<userId>` | `pages` | always |
| `deployment:model` | `deploymentModel`, `botTemplates` | always |
| `preferences:<userId>` | `preferences`, `memory` | always |
| `vault:<userId>` | `vault` | this person has a credential provider origin |

Sources: `packages/adapters/src/meetings/calendar/calendar-notifications.ts:2-4`; `packages/adapters/src/personal-calendar/native-calendar.ts:50-54`; `packages/adapters/src/devices/execution/device-invocations.ts:34`; `packages/db/src/pages/page-collaboration.ts:8`; `packages/db/src/spaces/space-changes.ts:9-12`; `packages/adapters/src/credential-providers/external-credentials.ts:179-200`; A:528-545, 584-600.

## Access

`userId` and `spaceId` come from the authenticated request; no topic can be chosen by the caller. Signals carry no content except the alert, which is published per person and filtered by space. Z9 must leave out the private chats of other members, also as bare signals.

## Transactions and order

No transaction. Subscribe first, then send the starting signals, so nothing falls between. The topic list of Z9 is read through the pool; the LISTEN connection belongs to `realtime_pool` and never serves queries.

## Build steps

1. `realtime.rs`: `pub struct Realtime`, `Realtime::new(pool)`, `subscribe(&self, topic) -> Subscription` (a stream of `Arc<str>` payloads, unsubscribes on drop), `subscribe_prefix(prefix)` for MSG-23, `publish(pool, topic, payload)`. If ORG-1 or MEM-1 already brought a publish function, keep theirs and call it.
   Per subscription use a small latch for signals (a flag and a `Notify`) and a bounded queue only for alerts; a `broadcast` channel would lose signals when a reader lags.
2. `threads_stream/pg.rs`: replace `demux` by `Realtime`. Its behaviour stays: a wake leads to a new read. Z4 gives it the catch-up it lacks today.
3. `notifications_stream.rs`: one function per source returning a stream of frames, `futures_util::stream::select_all`, heartbeat and session check around them.
4. Route `POST` and `GET /rpc/notifications/subscribe` in PostgreSQL mode; memory mode keeps the old frames.
5. Export `follow_space_changes(realtime, scope)` from `realtime.rs`: the device work wait of another area follows `device-invocation:<id>` the same way.

## Acceptance tests

`pg_realtime.rs`: 1. two topics, two subscribers, one connection in `pg_stat_activity`. (Z2) 2. `pg_terminate_backend` on the listener: new connection, empty payload for every topic, later signals arrive. (Z3, Z4) 3. malformed messages. (Z1) 4. 7,900 and 7,901 bytes. (Z5) 5. dropped subscriptions leave no topic. (Z14)

`pg_notifications_stream.rs`: 6. the first frames: roster, organizations, each kind of Z12 once, none twice. 7. every row of the scope table: allowed kind passes, another is dropped. 8. alert for this space, another space, broken JSON, 25 alerts to a stopped reader → newest 20. (Z8) 9. roster: change in an own private chat, another member's private chat (no signal), a new space joined while the stream is open. 50 events → at most one signal per 10 s (clock injected). (Z9) 10. session revoked: stream ends within the check interval. (Z7) 11. roster query fails at the start: alerts still pass, stream ends after the hold. (Z13) 12. `threads/subscribe` tests still pass unchanged.

## Traps

- An empty payload means "everything may have changed" for space topics, and is simply a wake for the others. For alerts it is not JSON and is ignored.
- The heartbeat frame here is a plain object, not the event of `threads/subscribe`.
- Many threads: one person can have thousands of topics in Z9. Keep the map keyed by topic and change only the difference on each re-read.

## Open points

- Memory mode and the demo server keep the three fixed frames.
