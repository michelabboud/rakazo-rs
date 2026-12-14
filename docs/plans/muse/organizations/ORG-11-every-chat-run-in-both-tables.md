# ORG-11 · Every run started from a chat exists in both run tables

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (`run_settlement`), MEM-1 (`space_changes`). Run it **early**: TOOL-1, TOOL-2, TOOL-8, TOOL-10, MSG-10 and ORG-12 to ORG-15 need the canonical row |
| Grade | **B** (the most used write path; a worker claims the result at once). Deep review after the run |
| Size | no new procedure, `threads/send` changes; about 700 new lines without tests |
| Files you may create or edit | create `crates/db/src/run_create.rs`, `crates/db/src/send_routing.rs`, `bins/api/tests/pg_send_runs.rs`; edit `bins/api/src/store_pg.rs` (only inside `send_message`, `load_send_receipt`, `repair_receipt_wakes`), `crates/db/src/routines.rs` (only: `insert_run_mirror` calls the new module) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_create;` `pub mod send_routing;` |

**TT** = `apps/api/src/threads/thread-target.ts`.

## Scope

1. The one function that creates a run with its task, worker copy and job, and its use by a person's message to a bot (`threads/send` with `botId`).
2. The one rule that says whether a bot is busy in a chat and whether a message joins its run. Only the function and its tests; ORG-12 (messages in the app), ORG-13 (groups) and MSG-10 (`append_turn`, messages from outside) use it.

Not in it: messages to a bot that is already working (ORG-12), groups (ORG-13), outside messages (MSG-10 owns `append_turn` and builds it on both modules of this package), tasks of the public API (trigger `api`; they keep their own insert, as TOOL-1 expects), checking that a model is set up (open point).

## Today in Rust

- `store_pg.rs` `send_message` (2642 to 3313) inserts only `public.rakazo_runs` and the job. The tables `tasks` and `runs` get no row, so everything that refers to a run by `runs.id` (effects, steering, groups' optional replies, sent-outside marks) has nothing to refer to.
- `crates/db/src/routines/claim.rs` (172 to 245) and `routines.rs` `insert_run_mirror` (238), `seal_task_prompt` (292) create all four rows for routines. This is the pattern.
- The event of a send lacks fields the clients read (C6). The author's name in it is the e-mail address.
- `load_send_receipt` (2400), `replay_send` (2536), `repair_receipt_wakes` (2558) give a repeated send its first answer.

## Tables

`tasks` (`id, spaceId, botId, threadId, userId, prompt` sealed, `status`, times), `runs` (`taskId`, `status`, `trigger`, `sourceMessageId`, `clientNonce`, `retryOfRunId`, `routineId`, `delegatedFromRunId`, `groupReplyOptional`, `modelProvider`, `modelId`, `thinkingLevel`, `modelPinned`, times; unique (`spaceId`, `clientNonce`) and `retryOfRunId`), `public.rakazo_runs`, `public.rakazo_jobs`, `messages.runId`, `events`, `users.name`.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| C1 | A new run = one `tasks` row (`queued`), one `runs` row (`queued`, `leaseFence` 0), one `rakazo_runs` row with the same id, task id, space, bot, thread, person, trigger and times, and one job `run.continue` with key `run:<id>` and payload `{"runId"}`. All in the caller's transaction. | TT:851-877 |
| C2 | The prompt is sealed twice: for `tasks` at table `tasks`, column `prompt`, row = task id, owner = thread id; for the copy as `insert_run_mirror` does it today. Without a key ring both are plain. | — (existing Rust rule) |
| C3 | `clientNonce` of the run: `send:<message id>` if the send had a nonce, else null. A group adds `:<bot id>` (ORG-13). | TT:162-169 |
| C4 | After the insert, `messages.runId` = the run. `runs.sourceMessageId` = the message. | TT:875, 878 |
| C5 | Older queued runs of this bot in this thread with trigger `user` (and a source message with role `user`) or `reaction` are cancelled, except the new one: run, task, attempt and copy through `cancel_locked_thread_run`, their jobs deleted. No event, no note in the chat. A run that a worker has taken meanwhile goes on. Keep today's limit to the sender's own runs. | TT:259-289, 879-883 |
| C6 | Event `thread.message.created`, `runId` = the run, payload: `messageId, seq, role, blocks, author {id, name}, callId, runIds, replyToMessageId, replyQuote, replyQuotes, replyPreview`. Fields without a value are left out, except `replyPreview`, which is null for a reply whose parent is gone. `name` = `users.name`. | TT:884-903; `packages/db/src/threads/messages.ts:475-493` |
| C7 | `callId` comes from a nonce with the call prefix; the contract has the function. | TT:560 |
| C8 | Answer: `taskId` = the task's id, `runId`, `seq`, `runIds` = [run]. | TT:248-257 |
| C9 | A repeated send (same thread and nonce) answers with the ids of the first: the run ids in its event, else the runs with this `sourceMessageId` in the order `createdAt, id`, else the message's `runId`. Runs that are `queued` or `waiting_takeover` get their job again if it is missing. | TT:187-246, 87 |
| C10 | Before anything is written: shared lock `pg_advisory_xact_lock_shared(hashtextextended(<space id>, 0))`; then `deletingAt` or `pausedAt` set → 409 "Space deletion is already in progress". (A paused space is refused earlier with 403.) | TT:570-571; `packages/db/src/spaces/spaces.ts:298-310` |
| C11 | After the commit: notify the thread, then the signal `runs` for the space (MEM-1 `space_changes::publish`). Failure of either is logged only. | TT:1213-1215 |
| C12 | The whole transaction is repeated on SQLSTATE 40001 and 40P01, three attempts, limit 20 s. | TT:1191-1193; `packages/db/src/database/transaction-retry.ts:9-12` |

**Busy or not (`send_routing`).** Read after the thread lock: the bot's active runs in this thread with status, trigger, person, lease fence, `inChat` of their routine, and the source message's channel. **E** = `packages/db/src/threads/events.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| H1 | *Holds the chat*: status in `QUEUE_HOLDING_RUN_STATUSES`, and not a routine's run whose routine has `inChat = false`. | TT:799-806; E:543-568; `packages/db/src/runs/chat-holding-runs.ts:3-17` |
| H2 | *Can be joined*: the run's person is the sender (a run acts with its person's accounts) and `message_steers_run` with the triggers and the channel ids of message and run. A `messaging` message never joins a run whose source message lost entries and shows no channel. | TT:105-116; E:570-579 |
| H3 | A run that waits for a takeover does not hold the chat for a message that passes it: `message_bypasses_takeover_wait(run, joinable)`; a message from an outside group counts as joinable here. | E:580-582; TT:799-806 |
| H4 | Choice among the holding runs: the first that can be joined; else the first conversational one; else the first. Order them by `createdAt, id`. None: `New`. | E:584-588; TT:807-810 |
| H5 | A waiting message is one row in `steering_messages`: message, bot, sender, `runId` = the run if it is joined, else null, `originTrigger`, model columns. Its `id` has no default. | TT:811-822; E:626-646 |

## Access

Unchanged: `lock_membership` and `lock_chat` decide. The function of this package trusts its caller and says so in its doc comment.

## Transactions and order

Space lock → membership → thread row → message → task → run → copy → job → cancel older ones → event → commit. The copy is written before any other transaction can see the `runs` row. Space keys are loaded before the transaction.

## Build steps

1. `run_create.rs`:
   ```rust
   pub struct NewRun<'a> { pub space_id, pub bot_id, pub thread_id, pub user_id: &'a str, pub prompt: &'a str, pub trigger: &'a str,
       pub source_message_id: Option<&'a str>, pub client_nonce: Option<&'a str>, pub retry_of: Option<&'a str>,
       pub group_reply_optional: bool, pub model: Option<PinnedModel<'a>> }
   pub struct CreatedRun { pub run_id: String, pub task_id: String }
   pub async fn create(tx, key: Option<&DataKey>, run: NewRun<'_>, now) -> Result<CreatedRun, sqlx::Error>;   // C1, C2
   pub async fn insert_copy(tx, key, run_id, prompt) -> …;       // the body of today's insert_run_mirror
   pub async fn cancel_superseded(tx, thread_id, bot_ids: &[String], user_id: Option<&str>, keep: &[String]) -> Result<Vec<String>, sqlx::Error>;  // C5
   pub async fn wake(tx, run_id) -> …;                            // only the job of C1, for existing runs
   ```
2. `send_message`: replace the insert for `public.is_none()`; the branch for public tasks stays byte for byte.
3. C9 in `load_send_receipt`; messages sent before this change (copy only) must still replay.
4. Move `lock_space_for_work` (C10) to `run_create.rs` as `space_takes_work(tx, space_id)`; ORG-12 to 15 and MSG-10 use it.
5. `send_routing.rs`: pure `choose(runs: &[ActiveRun], message: &Incoming) -> Route` with `Incoming { user_id, trigger, channel_id: Option<&str>, from_group: bool }` and `Route::{New, Join { run }, Wait { run }}`; `active_runs(tx, thread_id, bot_ids)`; `add_steering(tx, NewSteering { .. })`. `send_message` does not call them yet: a message that waits needs TOOL-8 and TOOL-10.

## Acceptance tests (`bins/api/tests/pg_send_runs.rs`)

1. One send: one row in each of the four tables, equal ids, both prompts open to the same text, message and event point to the run. (C1 to C4, C6)
2. Without a key ring: the same with plain text. (C2)
3. The worker's claim path of T5 takes the run to `completed`: both tables agree. (C1)
4. Two sends while nothing works: the first run is `cancelled` in both tables and its task too, its job is gone; the second is queued. A routine's queued run stays. (C5)
5. Same nonce twice, and 20 times at once: one message, one run, equal answers. (C9)
6. Replay of a message stored by the old code, with only the copy. (C9)
7. Replay when the job was deleted: the job is there again. (C9)
8. Reply to a message, with a picked quote, with a parent that was deleted: payload fields. (C6)
9. Space being deleted: 409 and no row. (C10)
10. Public task: rows as before, none in `runs`. (Scope)
11. Error forced after the message insert (a bot id that does not exist, or a closed connection): no row in any table. (order)
12. `choose`: table over status × trigger × same or other person × `inChat` × channel. (H1 to H4)

## Traps

- `rakazo_runs.task_id` was the run id for app sends. It is now the task id. Check every reader of it for app runs (`grep task_id crates/db/src/public_tasks.rs`): public reads are limited to trigger `api` or null.
- `runs.clientNonce` is unique per **space**, so it must hold the message id, not the client's text.
- `runs` and `tasks` use `timestamp(3)` without zone in UTC, `rakazo_runs` has its own types. Bind and read as the routine code does, with `pg_timestamp`.
- `runs.taskId` has a foreign key: insert the task first. The message comes before the run (`sourceMessageId`).
- The trigger `refuse_runs_in_paused_space` raises `RKZ01` in a paused space. The access check answers first; for the race use the shared check of the guide.

## Open points

- TS refuses a message when the person has no usable model: 400 "Connect a model to start a run." (`thread-send.ts:38-49`). Rust has no check on PostgreSQL. The models area (MOD-4) owns the question "has a model"; when its function exists, call it before the transaction. Until then the run fails later with the worker's text.
