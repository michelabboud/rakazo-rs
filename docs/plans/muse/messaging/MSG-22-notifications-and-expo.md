# MSG-22 · Notifications on phones: Expo, members' messages, receipts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-21 (registered devices); TOOL-8 (`run_turn/notify.rs` with the trait `PushSender`). MTG-15 only for X19 |
| Grade | **B** (outside calls, a job). Deep review after the run: what leaves the server and who gets it |
| Size | 1 job, 1 outside service; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/expo_push.rs`, `crates/db/src/chat_notices.rs`, `bins/worker/src/push_delivery.rs`, `bins/api/src/member_notices.rs`, `crates/adapters/tests/expo_push.rs`, `bins/worker/tests/pg_push_delivery.rs`, `bins/api/tests/pg_member_notices.rs`; edit `bins/worker/src/run_turn/notify.rs` (plug in the sender; move shared SQL out), `bins/worker/src/dispatch.rs` (one arm `push.receipt`) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod expo_push;` · `crates/db/src/lib.rs`: `pub mod chat_notices;` · `bins/worker/src/lib.rs`: `mod push_delivery;` · `bins/api/src/lib.rs`: `mod member_notices;` · the send handler of `threads/send` in PostgreSQL mode: one call after the commit |

**X** = `packages/adapters/src/notifications/expo-push.ts`. **N** = `packages/adapters/src/runs/lifecycle/run-notifications.ts`.

## Scope

1. A client for the Expo push service and the delivery of one notice to all devices of a person.
2. The real `PushSender` behind the notices TOOL-8 decides (finished, failed), and the questions of TOOL-5, TOOL-11, TOOL-37.
3. The notice to the other members when a person writes in a shared chat.
4. The job `push.receipt`.

Not in it: which run ends with a notice and with which title (TOOL-8, T8-19 and T8-20; the question tools set theirs); the stream that carries alerts into open apps (MSG-24 reads what is published here); ringing (MTG-15); live status cards (MSG-23); the notice of a memory suggestion (the memory tools call `deliver_chat_notice` of this package, rule X21); the four-hour reminder (TOOL-14 calls `has_push_recipient` and `deliver`).

## Today in Rust

- No Expo code, no reader of `push_registrations`, no handler for `push.receipt`.
- TOOL-8 brings `notify.rs` with a `PushSender` that does nothing. If its SQL for members, snoozed members or the alert is private there, move it into `chat_notices.rs` unchanged and call it from both places: one copy only.
- Jobs: `rakazo_db::queue::{Job, Queue::enqueue}`; HTTP: `reqwest` as `crates/adapters/src/messaging_rest.rs` uses it. The two Expo addresses are fixed, so `safe_http` is not needed; redirects are off.

## Tables

Read: `push_registrations`, `session.expiresAt`, `"user".notificationSounds`, `"user".name`, `space_members`, `member.role`, `threads`, `thread_reads` (`unread`, `snoozedUntil`), `bots`, `chat_groups`, `chat_group_members`. Write: `push_registrations` (through MSG-21), `public.rakazo_jobs`.

## What the database does itself
- Row security gives `push_registrations` and `call_push_devices` only a system policy: open a system context (`crates/db/src/row_security.rs`) with a reason, else the rows are simply not visible.
- `thread_reads` refers to (`spaceId`, `userId`) in `space_members` with cascade. The badge test must insert memberships first, and when a guest leaves their read marks go by themselves.
- `threads` must belong to exactly one owner (`threads_owner_chk`).

## Behaviour

### The notice to one person

| Id | Rule | TS file:line |
|---|---|---|
| X1 | A notice has: `kind` (`completion`, `failure`, `help`, `takeover`), `title`, `body`, `botId`, `threadId`, optional `messageId`, `runId`, `groupId`, `badge`, sender (`botId`, `name`, `avatar`), plus the space. | N:266-329; X:40-66 |
| X2 | Devices used: registrations of the person whose session is alive. Session row missing → skip, keep the registration (a replacement may be on its way). Expired → end that session (MSG-21 E10), skip. Lookup failed → log, skip. After these lookups the registrations are read a second time and only those that are still there with the same token and session are used. | X:485-516 |
| X3 | Kinds `help`, `takeover`, `failure` are urgent: `priority: "high"`; and `sound: "default"` when the person's `notificationSounds` is true (an error reading it means no sound). A completion has neither. | X:325-334; `packages/contracts/src/threads/thread.ts:22-24` |
| X4 | All devices at once. One accepted → delivered. None accepted and at least one failed → the first failure is returned. All others are logged with the token digest, never the token. No device, or all gone → `undeliverable`. | X:319-355 |
| X5 | Title at most 100 characters, body at most 180, counted in Unicode scalar values; a cut text ends in `…` inside the limit. | X:29-30, 365-367, 563-566 |
| X6 | Payload for an ordinary device: `to`, `collapseId` = thread id, `badge` if known, `tag` = thread id, `title`, `body`, `data`, `mutableContent: true` if there is a sender, priority and sound by X3. | X:372-376, 392-401 |
| X7 | Payload for `android_sender`: `to`, `collapseId`, `badge`, priority; **no** `tag`, `title`, `body`, `sound`. Title and text travel in `data` as `notificationTitle`, `notificationBody`, `notificationSound: true` (only with sound), `notificationBadge`. | X:378-391 |
| X8 | `data`: `kind`, `sender`, `botId`, `threadId`, `messageId`, `runId`, `deliveryId` (a new UUID per device), `spaceId` (if not empty), `groupId`. Absent fields are left out. | X:40-66 |
| X9 | While the JSON is longer than 3,300 bytes and the body limit is above 1: halve the limit, cut the original body again, rebuild. | X:402-407 |

### Expo

| Id | Rule | TS file:line |
|---|---|---|
| X10 | `POST https://exp.host/--/api/v2/push/send`, JSON, `accept: application/json`; with `EXPO_ACCESS_TOKEN` (trimmed, not empty) as bearer. 15 seconds per attempt, answer at most 64 KiB (`Expo push response is too large.`). | X:19-21, 33-34, 533-557 |
| X11 | Again after 1 and then 2 seconds when the status is 429 or 500 and above, or the first ticket says `MessageRateExceeded`. A network failure counts as 503. The caller's own cancellation and a too large answer are not repeated. | X:22-23, 464-471, 521-527, 552-556 |
| X12 | Answer `data` is one ticket or a list; the first counts. Ticket error `DeviceNotRegistered` → remove this token of this person, `undeliverable`. | X:106-114, 409-416 |
| X13 | Success status without a readable body → `Expo push returned an invalid response.` | X:410-412 |
| X14 | Status 401, or an entry of `errors` with code `UNAUTHORIZED`: with a token set `Expo rejected EXPO_ACCESS_TOKEN; it may be revoked or belong to another project.`, without `Expo requires an access token for this project; set EXPO_ACCESS_TOKEN.` | X:144-155 |
| X15 | Other failures, in this order: `errors` → their messages joined by `; ` (missing message: `expo push error`); failed tickets → message, else error code, else `expo push ticket error`, joined by `; `; other status outside 200–299 → `expo push failed (<status>)`. | X:116-165, 417-419 |
| X16 | Accepted with a ticket id → job `push.receipt` `{userId, ticketId, tokenDigest}`, due in 15 minutes, at most 8 attempts, no key. A failure to enqueue is logged only. | X:24-25, 420, 473-483; `packages/adapter-kit/src/background-jobs.ts:170, 424-428, 887-892` |

### `push.receipt`

| Id | Rule | TS file:line |
|---|---|---|
| X17 | `POST https://exp.host/--/api/v2/push/getReceipts` `{"ids":[ticketId]}` with the same client and repeats. Still asked to wait → warn, done. Request failure by X14 or X15 → the job fails and is repeated. Receipt missing → warn `expo push receipt missing`, done. Status not `error` → done. | X:425-442 |
| X18 | `DeviceNotRegistered` → remove this digest of this person. Codes `ProviderError` and `MessageRateExceeded` → warn; any other → error log `expo push receipt error: <code or message or unknown>`. Done in all cases. | X:26-27, 443-461 |
| X19 | With MTG-15 present, a `DeviceNotRegistered` receipt also removes the Expo token from that person's `call_push_devices` rows whose `expoTokenDigest` is this digest; the token and its digest are removed, the row goes when it holds no other token. Use MTG-15's function, which compares by revision. | X:444-454 |

### Who hears of it

| Id | Rule | TS file:line |
|---|---|---|
| X20 | `deliver_chat_notice(space, recipients, notice, group, external conversation, bot)`: for an external conversation the `messageId` is dropped. For a completion, people with `thread_reads.snoozedUntil` later than now are left out; if that lookup fails, everybody stays in. Then one chat alert per person (TOOL-8 T8-21 publishes it), then pushes, 5 people at a time. The badge is X22; if it fails it is left out. A failure for one person is logged and does not stop the next. | N:266-347 |
| X21 | `retry_on_failure`: lookup failures and the first push failure are returned to the caller instead of being logged. Used for the failure notice of a routine, which is sent from a job. | N:87, 104-119, 289, 346; `packages/adapters/src/runs/assembly/run-routines.ts:114-135` |
| X22 | The badge: number of unread chats the person's inbox lists, over all spaces the sidebar shows: the spaces the person belongs to in the home organisation of the current space, and those where the role is guest. A chat counts if read state is unread, not snoozed, not from an outside messenger, and it is one of: a shared bot's chat, the person's own chat with a private bot, a group with at least `GROUP_MEMBER_MIN` bots; archived bots and groups do not count. Copy the SQL at the cited lines. | `packages/db/src/threads/unread-inbox-chats.ts:9-52`; `packages/db/src/spaces/spaces.ts:226-238` |
| X23 | A person's message: everyone else in the space is told, as for a reply, if the message alerts: no call turn, not a reaction, and at least one block with text that is not empty. Not for a private chat or an outside messenger's thread. Not when the bot's `notifyOnFinish` is off; a group always. | N:136-180; `packages/core/src/messages/message-replies.ts:182-205`; `apps/api/src/threads/thread-target.ts:1216-1231` |
| X24 | Its notice: kind `completion`; title = group name or bot name, else `Chat`; body = `<author>: <text>` with the author's display name (else `Someone`), without Markdown, at most 180; `botId` = the chat's bot, for a group the first member by `createdAt`, then `botId`; `messageId`. Sender identity only for a bot chat. | N:181-197 |
| X25 | The call after `threads/send` runs in its own task after the commit. The answer to the sender never waits for it, an error is only logged. | `thread-target.ts:1223-1231` |

## Access

Recipients come from the database at the time of sending: `space_members` of the run's or chat's space, or the one person. A former member gets nothing. Title and body are passed only to recipients; the runtime secrets of a run are removed from the text by the caller before (TOOL-8). `deliver` takes a person's id from server code only; there is no RPC.

## Transactions and order

No transaction is open during any request to Expo. Removing a token is MSG-21's `remove` with its lock. Members' messages: commit of the message → thread event → this notice.

## Build steps

1. `expo_push.rs`: `ExpoClient { http, base, token: Option<Secret> }` (base replaceable for tests), `send(payload) -> Result<SendOutcome, ExpoError>` with `SendOutcome::{Accepted{ticket: Option<String>}, NotRegistered}`, `receipt(id) -> Result<ReceiptOutcome, ExpoError>`; pure function `build_payload(device, notice, sound)`. Delays are a constructor argument.
2. `chat_notices.rs`: `space_member_ids`, `members_snoozing`, `unread_inbox_chats(user, space)`, `member_message_notice(space, thread, author) -> Option<…>`, `publish_chat_alert(pool, user, &ChatAlert)`.
3. `expo_push.rs` also holds `pub trait DeviceBook` (list, session expiry, end session, remove, sound preference, enqueue receipt) and `PushDelivery<B: DeviceBook>` with `deliver` (X2–X9) and `has_push_recipient`. The adapters crate knows no database; worker and API each implement the trait in a few lines over MSG-21 and the queue.
4. `push_delivery.rs` (worker): the implementation, `PushSender` for `notify.rs`, and the `push.receipt` arm. `member_notices.rs` (API): the implementation, X23–X25.
5. `EXPO_ACCESS_TOKEN` is read once at start beside the other settings and added to `.env.example` by the coordinator (name it in the report). Without the setting pushes are still sent.
6. Avatar: leave `sender.avatar` out and send `sender` with `botId` and `name`. See open points.

## Acceptance tests

`crates/adapters/tests/expo_push.rs` with a local HTTP server: 1. both payload shapes, field by field (X6–X8). 2. Emoji and long texts: limits and 3,300 bytes (X5, X9). 3. 429 twice then success; 503 three times; `MessageRateExceeded`; connection refused; number of requests and waits (X11). 4. Texts of X13–X15, with and without a token; the token appears in no error and no log. 5. Two devices, one gone, one accepted (X4, X12).

`bins/worker/tests/pg_push_delivery.rs`: 6. live, expired, missing session; a sign-out between the two reads (X2). 7. Sound on and off, per kind (X3). 8. Receipt job: every branch of X17, X18; job row has `run_at` about 15 minutes ahead and 8 attempts (X16). 9. Space of 12 members, one snoozed, one failing: others get theirs (X20). 10. Failed routine with `retry_on_failure` returns the error (X21). 11. Badge: one case per condition of X22, including a guest's space and a group that is too small.

`bins/api/tests/pg_member_notices.rs`: 12. A message in a shared chat, a group, a private chat, a muted bot, an outside thread; a reaction; a file alone (X23, X24). 13. The send answers while the push server hangs (X25).

## Traps

- The TypeScript check for text in X23 covers any block with a `text` field, not only `kind: "text"`.
- `notificationSounds` is nullable: only `true` means sound.
- Expo answers 200 for a refused device: the ticket decides, not the status.
- In a group X24 sends no sender: the notice is about the chat, not one bot.

## Open points

- The bot's picture: TypeScript renders a small PNG or JPEG (`packages/adapters/src/notifications/notification-identity.ts:5-83`). Rust has no image library. Without `avatar` phones show the app's own drawing. Owner decision on the dependency; nothing else waits for it.
- Plain text from Markdown: use the function TOOL-8 brings for T8-19. Do not write a second one.
