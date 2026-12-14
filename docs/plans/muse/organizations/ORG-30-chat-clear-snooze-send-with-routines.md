# ORG-30 · Chats: clear, snooze, send together with routines

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-34 (`run_teardown`, `run_stop`), ORG-11 (`run_create`), ORG-12 and ORG-13 (`threads/send` complete), MEM-8 (`purge_cleared_conversation`), MEM-18 (`routines_pg/test_run.rs`). `sendWithRoutines` is the last build step: the other two can land before MEM-18 |
| Grade | **B** (deletes messages, ends and starts runs). Deep review after the run |
| Size | 3 procedures; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/{thread_clear,thread_snooze}.rs`, `bins/api/src/rpc_thread_writes_pg.rs`, `bins/api/src/rpc_thread_writes_pg/{clear,with_routines}.rs`, `bins/api/tests/pg_thread_writes.rs`; edit `bins/api/src/store_pg.rs` (only inside `send_message`: a callback before the commit), `bins/api/src/routines_pg/test_run.rs` (only to take a transaction from outside) |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `bins/api/src/app.rs`: mount in PostgreSQL mode · `bins/api/src/pg_procedures.rs`: the three procedures |

**T** = `apps/api/src/routes/threads.ts`, **E** = `packages/db/src/threads/events.ts`, **R** = `packages/db/src/threads/thread-reads.ts`, **U** = `apps/api/src/routines/routines.ts`.

## Scope

`/rpc/threads/clear`, `/rpc/threads/snooze`, `/rpc/threads/sendWithRoutines`.

Not in it: `threads/react`, `skipImage`, `followUp` (TOOL-35); `threads/send` (ORG-11 to 13); stop and retry (ORG-15).

## Today in Rust

Memory only, in `bins/api/src/rpc_threads2.rs`: `clear` (1877), `snooze` (1896), `send_with_routines` (2478), `MAX_SNOOZE_MS` (87). `resolve_chat` in `conversation_scope.rs` finds the chat and checks access. Contract inputs: `crates/contracts/src/threads_rpc.rs`.

## Tables

`threads`, `messages`, `events`, `thread_reads`, `runs`, `tasks` and the run copy, `computer_execution_leases`, `artifacts`, `bots`, `chat_groups`, `routines` (read).

## Behaviour: `snooze`

| Id | Rule | TS |
|---|---|---|
| Z1 | `until` not later than now, or more than 366 days ahead: 400 "Pick a time within the next year". | `apps/api/src/threads/thread-read-state.ts:55-70` |
| Z2 | `null`: set `snoozedUntil` to null on this person's row, if there is one. | R:199-205 |
| Z3 | Else thread lock; row of (thread, person) with `snoozedUntil`; a new row gets `lastReadSeq` = `nextMessageSeq` - 1, `unread` false. An existing row keeps its other values. | R:206-218 |
| Z4 | `{ok: true}`. Send the signal that `threads/markRead` in Rust sends, if it sends one. | T:784-788 |

## Behaviour: `clear`

One transaction, in this order (E:327-462):

1. In a group: the group row `FOR NO KEY UPDATE`. Then the thread row `FOR UPDATE`.
2. `thread_reads`: delete rows without `snoozedUntil`, set `unread` false on the others (R:74-84).
3. Active runs of the conversation, including helper runs that a message of this thread started: cancel (ORG-34 `active_conversation_runs`, `cancel_runs`); their computer leases get an end in the past, the rows stay.
4. Find the helper threads: those with a `background_helper` run whose source message is in this thread; in a bot chat also the bot's helper threads (`helperBotId`) without any run.
5. Artifacts whose MIME type is in `STEP_SCREENSHOT_MIME_TYPES` (`packages/contracts/src/threads/attachments.ts:27`) and whose run wrote a message in this thread or a helper thread: delete the rows, remember the storage keys.
6. Delete all messages and events of these threads. The database removes what hangs on messages and sets the references in runs and quotes to null.
7. Helper threads with a summary: summary null, `historyCompactionGeneration` + 1.
8. This thread: summary null, generation + 1, and `historyCompactedUpToSeq` = `nextMessageSeq` - 1 if `nextMessageSeq` is above 0. `nextMessageSeq` is **not** reset.
9. `updatedAt` of the bot or the group. Event `thread.cleared` with `{}`; its bot = the chat's bot or the group's first member; a group without members: 404.

| Id | Rule | TS |
|---|---|---|
| C1 | After the commit: thread signal; `runs` signal if a run was cancelled; in a bot chat a signal on `incoming-calls:<thread's userId>`; stop running work (ORG-34 `stop_runs`); remove the files, failures logged. | E:446-455; T:429-460 |
| C2 | Then J22 of MEM-8 with the generation **before** step 8. Not for the private chat of a member with a shared bot. A failure does not change the answer. | T:461-463 |
| C3 | `{ok: true}`. Pages, other files, routines and memories stay. | E:327-462 |

## Behaviour: `sendWithRoutines`

| Id | Rule | TS |
|---|---|---|
| S1 | Before anything is written: the checks of `routines/testRun` for each different routine id, in the order given. | T:324-331; U:353-368 |
| S2 | Prompt = the routine's prompt with skill references expanded (MEM-13). Nonce `routine-run:<user>:routine-mention:<clientNonce>:<routine>`. | T:332-341; U:394-396 |
| S3 | One of these runs exists already: nothing new is written, the saved ones are the answer. The same if a parallel request wins on the unique nonce. | T:342-354, 376-382 |
| S4 | Text, files or pages in the input: the message as `threads/send`, and the routine runs in the **same** transaction. Only routines: all runs in one transaction. | T:363-375 |
| S5 | A run of a routine: in the bot's own chat, trigger `routine`, `routineId`, model pin of the routine read inside the transaction; created through ORG-11 `run_create::create`. | U:425-465 |
| S6 | Answer `{routineRunIds, send?}`; ids by `createdAt`, `id`. | T:383-386 |

## Access

Target not archived, else 404; access as `threads/send`. A private chat can be cleared only by its member.

## Transactions and order

Group → thread, as all writers. Files, machines and signals after the commit. The queue is told after the commit.

## Build steps

1. `thread_snooze.rs`, handler. 2. `thread_clear.rs`: `clear(pool, &ClearTarget) -> Cleared { event_seq, work: StoppedWork, generation_before, files }`. 3. Handler with C1, C2. 4. `send_message` gets `before_commit: Option<…>`, which runs in its transaction; a replayed message never calls it. 5. `with_routines.rs`.

## Acceptance tests (`bins/api/tests/pg_thread_writes.rs`, after `restart()` where rows are claimed)

1. Snooze: past, 367 days, null without a row, new row with the right `lastReadSeq`, existing unread row. (Z)
2. Clear: messages, events, helper threads' messages and screenshots gone; a page and a file of the same chat still there; the next message continues the numbers; a snooze stays. (steps 2 to 8)
3. Clear of an empty chat, of one with one message. (step 8)
4. Clear while a run works: cancelled in both tables, its late reply writes nothing. (step 3)
5. Clear and send at the same time, 20 rounds: the message is wholly before or wholly after.
6. A member's private chat: the other chats of the bot stay, J22 is not called. (C2)
7. Group: signal, event with the first member, group time.
8. Two routines and a text: one message, two runs. The second routine is not allowed: nothing written. Only routines. Same request twice and in parallel: the same ids. (S)
9. A send with the same nonce and other routines: the saved runs, none added. (S3)
10. Another space, another member of a private chat, archived bot: 404 for all three.

## Traps

- `historyCompactedUpToSeq` is 0 for one message. Test `nextMessageSeq`, not the result.
- Step 6 sets `runs.sourceMessageId` to null. Steps 3 and 4 find helper runs through it, so they come first.
- The computer lease rows must stay: their fence keeps counting.

## Open points

None.
