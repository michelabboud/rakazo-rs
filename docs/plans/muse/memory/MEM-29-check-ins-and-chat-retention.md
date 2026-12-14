# MEM-29 · Daily check-ins, parking forgotten work, and how long chats are kept

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-14 (`bins/worker/src/sweeps/mod.rs`, leader), TOOL-1 (offer of tools), MEM-1 (signal), the scratchpad repository of T6 |
| Grade | **B**: passes over all spaces; the third one deletes messages. Deep review of `chat_retention.rs` after the run. |
| Size | 3 passes; about 800 new lines without tests |
| Files you may create or edit | create `bins/worker/src/sweeps/{check_ins,chat_retention}.rs`, `crates/db/src/{check_ins,chat_retention}.rs`, `crates/core/src/check_ins.rs`, `bins/worker/tests/pg_check_ins.rs`, `crates/db/tests/pg_chat_retention.rs` |
| Shared lines | one line in the areas block of `sweeps/mod.rs`; module lines in `crates/db/src/lib.rs`, `crates/core/src/lib.rs`; `.env.example`: `CHAT_HISTORY_RETENTION_DAYS`; TOOL-1's offer: one call `check_ins::tool_allowed`; C7: one condition each in TOOL-3's, TOOL-8's and TOOL-11's files, if merged |

## Scope

The three hourly passes of TOOL-14's list that no other package owns: park open work nobody touched, one daily check-in per bot, delete old chat history when the operator set a limit.

## Today in Rust

None. `bots."dailyCheckIns"` is stored and shown; nothing reads it. `pruned_message_nonces` exists and nothing writes or reads it (see R10). Reuse: `truncate_plain_text` (`crates/adapters/src/context.rs:434`) and `escape_prompt_data` (2403): move both to `crates/core` only if the crate order needs it, then leave a re-export.

## Tables

`bots`, `threads`, `spaces`, `space_members`, `scratchpad_items`, `routines`, `tasks` (prompt sealed), `runs`, `messages`, `events`, `steering_messages`, `pruned_message_nonces`.

## Behaviour

SI = `/home/michel/projects/rakazo/packages/adapters/src/routines/strategic-initiative.ts`, SP = `strategic-initiative.prompt.ts` beside it, HR = `/home/michel/projects/rakazo/packages/db/src/history/history-retention.ts`, RD = `retention-days.ts` beside it.

### Rhythm

| Id | Rule | TS |
|---|---|---|
| H1 | Parking, then check-ins: one pass, at most once an hour, never two at once, **beside** the other passes (own task), so that a long one does not delay the rescue of runs. A parking error is logged and the check-ins still run. An error of the check-ins: the hour does not count, the next tick tries again. | SI 142-180 |
| H2 | Both read bots in pages of 100 by id. | SI 69-104, 195-224 |

### Parking

| Id | Rule | TS |
|---|---|---|
| K1 | Items `open` whose `"updatedAt"` is 14 days old or older → `parked`. Bot: not archived, `"dailyCheckIns"` on. Space: not paused, not being deleted. Private items too. | SI 18-20, 58-68 |
| K2 | Not when the notes contain the id of a **pending follow-up**: a routine of the bot with the one-time marker that is active, or whose `"lastRunAt"` is less than 24 h ago. | SI 38-47, 94-96 |
| K3 | All of K1 is repeated in the UPDATE. `"updatedAt"` is set, as by every write. Signal `scratchpad` (or the kind T6 uses) to the space once per bot when something was parked. | SI 86-101 |

### Check-in

| Id | Rule | TS |
|---|---|---|
| C1 | Bot as K1, and: it has a chat; `"conversationMode"` is `shared`; a shared open item (`"memberUserId"` null) at least 12 h untouched; no active run that uses the computer (a background helper does not count); no check-in run created in the last 24 h; none created in the last 7 days that failed. A check-in run is one whose `"clientNonce"` starts with `strategic-initiative:`. | SI 106-140 |
| C2 | Items: at most 50 such, oldest first (`"updatedAt"`, id); those with a pending follow-up (K2) are dropped; the first 5 are used. None: no run. | SI 207-231 |
| C3 | The bot's creator is a member of the space. With billing on, the creator has model access (BIL's function; until it is merged and billing is on: no check-in). | SI 232-238 |
| C4 | Nonce `strategic-initiative:<bot id>:<floor(now ms / 86,400,000)>`. One transaction: thread FOR UPDATE, C1 and the membership again, nonce exists → nothing; task (queued, prompt sealed) and run (queued, trigger `routine`, **no** `"routineId"`, person = creator, chat = the bot's shared chat). A unique violation is "nothing". Both run tables as for every new run (TOOL-2 or ORG-11's function). Then the job `run:<id>`. | SI 274-337 |
| C5 | Prompt word for word from SP: title at most 300 characters; notes with white space collapsed, at most 220; both escaped; numbered; inside `<scratchpad_items>`. | SP 1-31 |
| C6 | `is_check_in(trigger, nonce)`: trigger `routine` and the prefix. Such a run is offered only `ask_user`, and every other name is refused when it is called. | SI 248-272 |
| C7 | A takeover or helper event in such a run ends it with `Daily check-ins cannot start a computer or helper.` No notification when it fails. A plain answer of the person in the composer to its question turns the run's trigger into `user`. | `runs/turn/run-turn.ts:86-91`; `runs/lifecycle/run-fail.ts:289-293`; `packages/db/src/threads/thread-ask.ts:401-407` |
| C8 | A final answer of exactly `NO_RESPONSE` is handled by TOOL-8 as for every routine run. | SP 26 |

C7's first two points are one condition each in TOOL-3's and TOOL-8's files, the third in TOOL-11's. If those packages are merged, edit the one line; if not, write the line into your report. Export `is_check_in` either way.

### How long chats are kept

| Id | Rule | TS |
|---|---|---|
| R1 | `CHAT_HISTORY_RETENTION_DAYS`: unset or blank = keep for ever, the pass is not registered. Digits only, 1 to 36,500; else the worker does not start: `CHAT_HISTORY_RETENTION_DAYS must be a whole number of days from 1 to 36500`. | HR 23-29; RD 1-20 |
| R2 | Once an hour. Chats in pages of 200 by id whose oldest message by `seq`, or oldest event by `seq`, was created before the cutoff (now − days). | HR 140-170, 173-190 |
| R3 | Per chat, transactions of at most 500 messages and 500 events until nothing is due. An error in one chat is logged with its id and the next chat follows. | HR 155-165 |
| R4 | Thread row FOR NO KEY UPDATE. Any active run of the conversation, or of a background helper whose source message is in it: nothing. | HR 44-55; `packages/db/src/runs/cancel-runs.ts:50-54` |
| R5 | Messages go as one unbroken run from the lowest `seq`, up to the first message that is not older than the cutoff and before the first message that has an unclaimed steering row. Runs, tasks, files and memory stay. | HR 57-77 |
| R6 | Events: older than the cutoff and older than the oldest message that stays, in `seq` order. | HR 78-92 |
| R7 | For every deleted message with a `"clientNonce"`: a row in `pruned_message_nonces` `{threadId, clientNonce, messageId, seq}`; existing ones stay. | HR 94-102 |
| R8 | Thread: `"historyCompactedUpToSeq"` = last deleted `seq`, `"historyCompactionSummary"` null, `"historyCompactionGeneration"` + 1. | HR 104-117 |
| R10 | Who accepts a message with a nonce must look into `pruned_message_nonces` when no message has it. MSG-10 T1 does. The web's `threads/send` does not: add the lookup there only if the file is free, else report it. | `packages/db/src/threads/events.ts:475-490` |
| R11 | A pinned message was deleted: signal `messagePins` to the space after the commit. | HR 119-125, 164; `run-runtime.ts:511-516` |

## Access

Passes of the server over all spaces, in a system transaction. Log ids and counts, never titles, notes or texts.

## Transactions and order

Parking: one UPDATE per bot. Check-in: C4. Retention: R4 to R8 in one transaction per chunk; compaction (MEM-10) and clearing take the same thread lock, and the raised generation refuses a summary that was being written.

## Build steps

1. `check_ins.rs` in core: nonce, predicate, prompt, with SP's cases. 2. Parking and check-in queries. 3. `chat_retention.rs` in db. 4. The passes and their registration. 5. The setting.

## Acceptance tests

1. An item 14 days old is parked, one of 13 days not; a follow-up that fired 23 h ago keeps it, 25 h ago not; switched off between read and write: stays. 2. Two sweeps at once: one check-in. The person starts a run between read and lock: none. 3. Each condition of C1 alone stops it; a running background helper does not. 4. A private bot, and a shared bot with only private items: none. 5. 60 stale items, the oldest 50 all with follow-ups: none. 6. Next day: a new one; after a failure: none for 7 days. 7. Title with `</scratchpad_items>`: escaped. 8. The run calls another tool by name: refused. 9. Setting `30d`, `0`, `36501`, `" 30 "`. 10. Chat with 1,200 old messages: three transactions, the rest is contiguous, the cursor is the last deleted `seq`, compaction works on what is left. 11. One old message behind a new one by `seq`: stays. 12. Waiting question, helper's included: nothing is deleted. 13. An unclaimed steering message: it and all after it stay. 14. The same nonce sent again after the message went: no second message. 15. A pinned one goes: one signal. 16. The runs of the deleted messages are still there.

## Traps

- "Once an hour" counts from the start of the pass and lives in the leader's memory; after a change of leader it runs again. C4 and R5 make that harmless.
- `seq` order, not `createdAt`, decides in R5.

## Open points

- `strategic-initiative` is the prefix in the database; keep it although the feature is called check-in.
