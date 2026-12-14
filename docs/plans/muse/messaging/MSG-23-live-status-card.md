# MSG-23 · The live status card on the phone's lock screen

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-15 (`crates/adapters/src/calls/apns.rs`, the settings `APNS_VOIP_*`, and its open point on HTTP/2); MSG-21 (session rules); MSG-24 (the shared listener) |
| Grade | **C** (device tokens; what of a chat leaves the server). Tests W1–W20 are written before the run by Ari or Opus |
| Size | 2 procedures, 1 background follower; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/work_activity.rs`, `crates/adapters/src/apns_activity.rs`, `bins/worker/src/work_activity.rs`, `bins/api/src/rpc_work_activity_pg.rs`, `bins/worker/tests/pg_work_activity.rs`, `bins/api/tests/pg_work_activity_rpc.rs`; edit `bins/api/src/rpc_push_pg.rs` (E8: end this session's cards) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod work_activity;` · `crates/adapters/src/lib.rs`: `pub mod apns_activity;` · `bins/worker/src/lib.rs`: `mod work_activity;` and one start call where the worker starts its loops · `bins/api/src/lib.rs`: `mod rpc_work_activity_pg;` · `bins/api/src/pg_procedures.rs`: `notifications/followWorkActivity`, `notifications/registerWorkActivityStarts` · `bins/api/src/rpc_mail2.rs`: the two arms at 1065–1070 |

**W** = `packages/adapters/src/runs/lifecycle/work-activity.ts`. **G** = `packages/adapters/src/notifications/apns-activity.ts`. **A** = `apps/api/src/routes/account.ts`.

## Scope

An iPhone shows a card with the bots that are at work. The phone registers the card's token; the server updates it as runs move, ends it when nothing is at work, and can start one on a phone that has none.

Not in it: ordinary notifications (MSG-22), ringing (MTG-15), the APNs connection itself (MTG-15 owns the client; use it, do not build a second).

Without APNs settings the feature is off: W1 answers `following: false`, W6 answers `{"ok":true}` and stores nothing. **If HTTP/2 is not decided yet, build everything behind the trait `ActivityPush` and leave the feature off; say so in the report.**

## Today in Rust

- `rpc_mail2.rs:2149-2205` answers both from memory and always says the support check is true. Memory mode keeps it.
- Nothing reads or writes the two tables; no run change reaches a follower.
- Run states: `crates/core/src/runs/run_state.rs`. Event payloads are sealed: open them with the helper that `bins/api/src/threads_stream/pg.rs` uses (`rakazo_db::content_read::open_json`).

## Tables

- `work_activity_tokens`: key `tokenDigest`; `userId`, `sessionId`, `ciphertext` (record id `work-activity:<digest>`), `lastState` (nullable), `lastWaiting` (int), `createdAt`.
- `work_activity_start_tokens`: key `tokenDigest`; `userId`, `sessionId`, `ciphertext` (record id `work-activity-start:<digest>`), `startedAt` (nullable), `createdAt`.
- Read: `public.rakazo_runs`, `bots.name`, `threads.groupId`, `events` (type `thread.progress`), `session`.

## What the database does itself
- Row security gives `work_activity_tokens` and `work_activity_start_tokens` only a system policy: open a system context (`crates/db/src/row_security.rs`) with a reason, else the rows are simply not visible.
- Both tables refer to the person with cascade, not to the session; W19 does the session's part.
- `startedAt` has milliseconds. For W18 read it back with `RETURNING` and compare with that value when putting the old one back; a time made in Rust would not match.

## Behaviour

### Registering

| Id | Rule | TS file:line |
|---|---|---|
| W1 | `followWorkActivity`: `token` optional, 64 to 512 hex characters. Without session: `UNAUTHORIZED`. Without token: `{"following": <feature on>}`, nothing stored. | A:695-699; `packages/contracts/src/threads/threads-rpc.ts:327-336` |
| W2 | With token: nothing of the person at work (W9, count 0) → `{"following":false}`, nothing stored. | W:106-107 |
| W3 | Else: a row of this digest of another person is deleted. An own row gets the new `sessionId` and `createdAt = now` and keeps `lastState`, so nothing is sent twice. No row: seal and insert. | W:108-140 |
| W4 | The start row of this person and session gets `startedAt = now`: this phone shows the work already. | W:141-147 |
| W5 | At most 5 cards per person: older ones by `createdAt` are ended on the phone (an end push, W15) and deleted. Then the person's cards are brought up to date (W12–W18). `{"following":true}`. | W:148-161, 56 |
| W6 | `registerWorkActivityStarts`: `token` as in W1 but required; without session `UNAUTHORIZED`; always `{"ok":true}`. Another person's row of this digest is deleted. Own row: new session and `createdAt`. New digest: the rows of this person and session are replaced, and the newest `startedAt` among them is kept, so a card the person closed does not come back for the same work. | A:708-718; W:167-219 |
| W7 | At most 5 start rows per person, older ones deleted. Then W12–W18. | W:220-236 |

### What the card shows

| Id | Rule | TS file:line |
|---|---|---|
| W8 | State JSON, keys in this order: `count`, `waiting`, `rows`; a row: `status` (`working` or `waiting`), `title`, `line`, `spaceId`, and `groupId` for a group, else `botId`. | W:17-36, 539-551 |
| W9 | Active runs of the person (`ACTIVE_RUN_STATUSES`), newest first, without background triggers and helper runs. One row per thread and bot: the newest, shown as waiting if any of them waits for the person. Waiting rows first, then the others, 4 at most; `count` and `waiting` count all rows. `title` is the bot's display name (`Bot` if empty). `since` is the start of the oldest counted run, `newest` that of the newest. | W:500-556, 63 |
| W10 | `line`: empty while waiting. Otherwise the newest `thread.progress` event of the run whose payload has `activity: true` and a text: trimmed, runs of white space as one space, at most 120 characters. An empty text clears the line. Read newest first in pages of 50, at most 10 pages; remember per run the last sequence read and its line (1,000 runs, oldest dropped) and read only newer events. | W:64-69, 558-601 |

### Keeping it current

| Id | Rule | TS file:line |
|---|---|---|
| W11 | A change in a thread concerns the people whose runs there are active or were updated in the last 10 minutes. For each of them W12 runs. | W:239-256, 71 |
| W12 | One look per thread and one per person at most every 3 seconds: the first change at once, a later one inside the window once at its end. | W:72-73, 324-342 |
| W13 | Read cards and start rows, then which of their sessions live (this person's, not expired), then the state. The time sent as `timestamp` is read before the state. | W:344-366 |
| W14 | A card ends if `count` is 0 or its session is dead. A card that does not end and whose `lastState` equals the digest of the state is skipped. The digest is HMAC-SHA-256 (hex) of the state JSON with the server's encryption key as TypeScript uses it. | W:368-376 |
| W15 | An ending card gets the empty state `{"count":0,"waiting":0,"rows":[]}`. Urgent: it ends, or more bots wait than `lastWaiting`. | W:377-383, 77 |
| W16 | Result `invalid` → delete the row. Ended and sent → delete. Ended and out of retries → delete. Sent → store digest and `waiting`, only while the row still belongs to this person. | W:384-400 |
| W17 | Anything `unavailable` → again after 30, 60, 120, 240 seconds, 4 times in all; a run without failure resets the count. | W:74-76, 402-409 |
| W18 | Starting cards: for start rows with a live session, no card for that session, and `startedAt` empty or before `since`. Only if the newest work is at least 10 seconds old; otherwise look again when it is. Claim first: update `startedAt` from the value read to now; no row changed → somebody else started it. `invalid` → delete the start row; `unavailable` → put the old `startedAt` back, only if it still holds the value the claim returned. One phone's failure does not touch the others. | W:416-493, 61 |
| W19 | Session replaced: both tables move to the new session. Session ended: start rows are deleted; card rows get `sessionId = "ended:<old id>"`, which no session has, so W14 ends them with the usual retries; then W12. Account about to be deleted: end every card now, then delete the rows. | W:259-318 |

### Apple

| Id | Rule | TS file:line |
|---|---|---|
| W20 | Topic `<bundle id>.push-type.liveactivity`, push type `liveactivity`. Update: priority 10 if urgent, else 5; expiration = timestamp + 300 s; body `aps`: `timestamp`, `event: "update"`, `content-state`. End: `event: "end"`, also `dismissal-date` = timestamp, expiration + 28,800 s. Start: priority 10, expiration + 300 s, `event: "start"`, `attributes-type: "WorkActivityAttributes"`, `attributes: {}`, `content-state`, `input-push-token: 1`, `alert` with title and line of the first row. | G:8-69 |

## Access

Every row is read by `userId` of the authenticated person or, in the follower, of the run. The state holds only that person's own runs. `sessionId` comes from the request. Nothing of a card is logged except the token digest.

## Transactions and order

Each step is one statement in the order of the table; no transaction spans a request to Apple. The claim in W18 is what keeps two processes from starting one card twice; TypeScript processes on the same database use the same claim. An update sent twice is harmless: the same state with a later timestamp.

## Build steps

1. `work_activity.rs` in `crates/db`: all statements, the state query (one SQL with bot name and group id), `session_ended`, `session_replaced`.
2. `apns_activity.rs`: `trait ActivityPush { send, start }` with result `Sent | Invalid | Unavailable`, and its implementation on MTG-15's client.
3. Follower in the worker: subscribe to all `thread:` topics of the shared listener and to the new topic `work-activity:<userId>`. In TypeScript every process follows its own commits; here one worker task follows the database signals, so API changes are seen too. The API only stores rows and publishes `work-activity:<userId>` with an empty payload. TypeScript ignores that topic.
4. Pending windows, retries and due starts live in the task's memory, keyed by person; a restart loses only a retry.
5. Account deletion (W19): offer `end_all(user)` in `bins/api/src/rpc_work_activity_pg.rs`; the account area calls it before its deletion.

## Acceptance tests

With a fake `ActivityPush` that records calls and a clock you can move. Worker: 1. three runs in two chats, one waiting: exact JSON (W8, W9). 2. step lines: long text, white space, cleared step, sixth page, only newer events on the second look (W10). 3. ten changes in one second: two looks (W12). 4. unchanged state sends nothing (W14). 5. work ends: end push, row gone (W14–W16). 6. four failures then success; five failures (W17). 7. urgent only when more bots wait (W15). 8. start: grace, claim by two followers at once, restored claim, dismissed card not started again, started again for later work (W18). 9. session ended, replaced, expired (W19). 10. the bodies of W20 field by field. 11. background and helper runs are not counted (W9). API: 12. W1–W7 with limits, another person's token, sixth card. 13. feature off.

## Traps

- The digest must be byte-equal to TypeScript's: key order of W8, no spaces, optional keys absent, text unescaped as `JSON.stringify` does. Otherwise only an extra push results, but test it with one fixed example.
- `startedAt` is compared with `since` of W9, not with the time of the last push.
- The work list counts runs in all the person's spaces.

## Open points

- HTTP/2 to Apple: owner decision, same as MTG-15.
- The grace timer and the retries follow a clock that can jump: use a monotonic clock for waiting, the wall clock only for stored times.
