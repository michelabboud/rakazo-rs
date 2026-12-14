# TOOL-8 · Ending a run, and the follow-up run for messages nobody took

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5, TOOL-2, TOOL-10 |
| Grade | B (two records of a run, several writers, one result). Deep review after the run. |
| Size | about 1,000 new lines without tests |
| Files you may create or edit | new: `crates/db/src/run_finish.rs`, `crates/db/src/run_followup.rs`, `crates/db/src/run_secrets.rs`, `bins/worker/src/run_turn/{finish,notify}.rs`; edit: `bins/worker/src/bot_message.rs` (becomes a thin call or is removed), `bins/worker/src/run_failure.rs`, `bins/worker/src/dispatch.rs` (completion and failure branches), `crates/db/src/run_settlement/cancellation.rs` (T8-16 only) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_finish;`, `pub mod run_followup;`, `pub mod run_secrets;` · `bins/worker/src/run_turn/mod.rs`: `pub mod finish;`, `pub mod notify;` |

## Scope

One transaction that ends a run as completed or failed with everything that belongs to it, the follow-up run for waiting messages, removal of what only this run needed, and the notice to people.

Not here: what the reply text is (TOOL-9), stop by a person (done in the API; T8-16 adds its leftovers), returning an answer to another bot (TOOL-22), helper results (TOOL-23), routine back-off and retries (MEM-32 H1 to H3; until it is in main keep what `bins/worker/src/routines.rs` does today and leave the call as a trait), memory jobs (area memory), the push service itself (area account).

## Today in Rust

- T5: `rakazo_db::run_settlement::{lock_worker_run, LockedRun::release, Release::{Completed, Failed}}` set copy, run, attempt and task together. Keep it as the only code that does.
- `bot_message.rs::persist_bot_completion` adds message and event to that transaction. `complete_fenced` in `run_store/pg.rs` is the other caller.
- Missing today: events `run.completed` and `run.failed`, the partial reply of a failed run, the follow-up run, cleanup, `bots."updatedAt"`, notices.

## Tables

`runs`, `attempts`, `tasks`, `messages`, `events`, `external_effects`, `steering_messages`, `secrets` (`kind` text; `userId`, `spaceId`), `bots."updatedAt"`, `routine_items` (area: see T8-9), `threads`.

## Behaviour

TS root `packages/db/src/` unless given.

| Id | Rule | TS |
|---|---|---|
| T8-1 | Order in one transaction: thread lock → copy and run lock with lease check → run, attempt, task, copy → delete the saved turn → (failed) settle steering → reply message and its event → routine items → `run.completed` or `run.failed` event → delete short-lived events → delete run secrets → steering cleanup → follow-up run → bot `updatedAt`. | `threads/events.ts:883-1026` |
| T8-2 | Conditions on the run: id, space, thread, bot, task, `running`, owner, fence. No row → `false`, nothing written, no notice. A missing attempt or task row is an error and rolls back. | `events.ts:894-946` |
| T8-3 | Transaction limit 20 s, because a reader may hold the thread for up to 15 s. Deadlock and serialization errors repeat as in T2-16. | `events.ts:863-865` |
| T8-4 | Completed: the last `steps` block gets `durationMs` = end − `runs."startedAt"`, rounded, when not negative. | `events.ts:845-861, 952-956` |
| T8-5 | Completed with blocks: bot message, `markUnread` as given, `toolHistory` = `{steps, transcript?}`. Without blocks: no message. | `events.ts:957-984` |
| T8-6 | Failed: a partial reply becomes a bot message with nonce `partial-reply:{run}`; the failure text itself goes only into `runs.error` and the event. | `events.ts:970-973`; `threads/messages.ts:355-362` |
| T8-7 | Event payload: completed `{}`; failed `{error, retryable?: true}`. | `events.ts:987-997` |
| T8-8 | `retryable` only when all hold: trigger `user`, first attempt (fence 1), no tool started, no partial reply, the model failed in a passing way or gave unusable output; and T8-13 returns true. | `packages/adapters/src/runs/lifecycle/run-fail.ts:162-172` |
| T8-9 | Notes about watched items (`routine_items` tool) are committed here when completed. Provide the call with a parameter `routine_items: Option<…>`; TOOL-25 fills it. | `events.ts:878-885, 985-986` |
| T8-10 | Short-lived events deleted at the end: all `thread.progress` of this run; `thread.meta` whose payload is exactly `{activity:{thinking:true}}` or `false`. The payload is sealed in the table, so select `thread.meta` rows of the run, open them and delete by id. | `events.ts:116-125, 998-1000` |
| T8-11 | Secrets deleted: kinds `run-secret:{run}`, `run-code:{run}`, `run-code-spent:{run}`, and those starting with `run-login:{run}:`, of the run's user and space. | `runs/run-secrets.ts:7-55` |
| T8-12 | Completed: claimed steering rows of the run are deleted, unclaimed ones get `"runId" = NULL`. Failed: only unclaimed rows with `originTrigger = 'routine'` are freed. | `events.ts:1006-1016`; `threads/thread-steering.ts:457-466` |
| T8-13 | Failed, before the partial reply is written: delete claimed rows already answered (claimed before the run's last text message, by `nextMessageSeq` in the `run.steering.claimed` events); then free rows whose message is newer than the run's source message. The source may be retried when it is a user message of this person in this thread and no newer message would answer. | `thread-steering.ts:236-312` |
| T8-14 | Follow-up run: none in a paused space; none without free rows. One conversation and one sender per run; the private chat first, else the oldest row's origin. None while another run of this bot holds the chat; a queued routine or webhook that has not started does not block a person's message. If a webhook or routine row is blocked, a channel row may still go. | `thread-steering.ts:314-374` |
| T8-15 | The follow-up's task prompt: the message text for webhook and routine, else `STEERING_CONTINUATION_PROMPT`. Trigger: `webhook`/`routine`; `follow_up` when every row came from the app; else `messaging`. `sourceMessageId` = newest row. Model pin only when all rows agree. The rows get the new run id, `claimedAt` null. | `thread-steering.ts:374-437` |
| T8-16 | A cancelled run leaves nothing open: delete its saved turn and secrets; effects behind its unanswered `ask` blocks become `denied`. Read block by block, so one unknown block does not hide a card. Add to `cancellation.rs` inside the same transaction. | `runs/run-secrets.ts:57-97` |
| T8-17 | After commit, in this order: notify the thread; notify the space topic `runs` (form as in T5's cancellation); wake the follow-up run through the queue; log `run.finished` with outcome and times. The queue row may also be inserted in the transaction (`enqueue_after_claim_in`); prefer that. | `events.ts:824-842`; `packages/adapters/src/runs/lifecycle/run-complete.ts:216` |
| T8-18 | New bot rows in the copy table: the follow-up needs both records. Create them with the function the API's send uses (`bins/api/src/store_pg.rs`); move it to `rakazo_db` if it is not there. | — |
| T8-19 | Notice on completion: not for triggers `created`, helper and background; only when the message marks unread, the text is not empty and no follow-up starts. Title `"{bot} finished"`, body the text without Markdown, cut at 180. On failure: title `"{bot} failed"`, body the error; not for a check-in, not when a follow-up or retry starts. | `run-complete.ts:235-252`; `run-fail.ts:288-302`; `lifecycle/run-notifications.ts:372-390` |
| T8-20 | Who gets it: a private chat → its member; a completion → all members of the space; everything else and a reply to another bot → the run's person. Not when the bot's `notifyOnFinish` is off (a group is always on; a routine's failure follows the routine's `notify`). Members who snoozed the chat get no completion. | `run-notifications.ts:37-73, 103-130, 283-294` |
| T8-21 | Delivery: `pg_notify` of a chat alert per person with the fields at the cited lines; then, through a trait `PushSender` with a default that does nothing, one push per person, 5 at a time. Errors are logged and end nothing. | `run-notifications.ts:266-370` |
| T8-22 | A failed run's text for people comes from `run_failure.rs` as today, with secrets redacted. | `run-fail.ts:129-132` |

## Access

Every statement names space, thread, bot and run from the claimed run. Recipients are read from `space_members` at that moment; a former member gets nothing.

## Transactions and order

One transaction (T8-1), then effects after commit. Reading the steering claims needs opened event payloads: load the space key before the transaction starts.

## Build steps

1. `run_secrets.rs`, `run_followup.rs` (T8-12 to T8-15).
2. `run_finish.rs`: `finish_run(pool, ring, FinishRun{…}) -> Result<Option<Finished{follow_up_run_id, message_id, first_response}>>`.
3. Change the worker's completion and failure paths to it. `persist_bot_completion` keeps its signature as a call with one text block, so its tests stay green.
4. T8-16.
5. `notify.rs`.

## Acceptance tests — `bins/worker/tests/pg_run_finish.rs`

1. Completed: both run records, attempt, task, message, two events, no `thread.progress` left, another `thread.meta` left (T8-1, 7, 10).
2. Lost lease: `false`, no change in any table (T8-2).
3. Failed with partial reply: nonce, error only in run and event (T8-6).
4. `retryable`: one case per condition, all false but the full one (T8-8).
5. A waiting message of the person: one follow-up run, trigger `follow_up`, rows moved, queue row exists (T8-14, 15).
6. Rows of two people and one channel: one run for the private chat first; the next finish makes the next (T8-14).
7. Paused space: no follow-up, rows stay (T8-14).
8. Failure after a claimed message was answered: that row is gone, an unanswered newer one gets a follow-up (T8-13).
9. Run secrets of this run are gone, those of another run stay (T8-11).
10. Cancelled while a card waits: effect `denied`, saved turn gone (T8-16).
11. Two workers finish the same run: one message (T8-2).
12. 30 finishes and 30 sends in one chat at once: no deadlock error, every message answered by a run or joined to one.
13. Notices: private chat, space, snoozed member, bot switched off, former member (T8-20).

## Traps

- `"completedAt"` and event times are UTC `timestamp(3)`; T5 sets the time zone in the transaction, keep that.
- Do not delete `external_effects` rows; only the saved-turn row goes.
- The copy's status and `runs.status` must never differ after commit. Only T5's functions write them.

## Open points

- Product analytics of TS (`events.ts:1096-1143`) are not ported: Rust has no analytics sender. Name it in the report.
