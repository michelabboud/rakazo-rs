# ORG-12 · A message to a bot that is already working

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-11 (`send_routing`, `run_create`), ORG-34 (`thread_stop`, `run_stop::finish_stop`, `is_stop_word`), **TOOL-8 and TOOL-10 must be in main first** (they take the waiting messages; without them a message written here would never be answered), TOOL-11 (answers typed as a message) |
| Grade | **B** (two people, one bot, one queue). Deep review after the run |
| Size | no new procedure; about 350 new lines without tests |
| Files you may create or edit | create `bins/api/src/send_after_commit.rs`, `bins/api/tests/pg_send_busy.rs`; edit `bins/api/src/store_pg.rs` (only inside `send_message`) |
| Shared lines | `bins/api/src/lib.rs`: `mod send_after_commit;` |

**TT** = `apps/api/src/threads/thread-target.ts`.

## Scope

`threads/send` with `botId` while a run of this bot holds the chat: join it, wait for it, or stop it.

Not in it: what the running turn does with a joined message (TOOL-10), the run that follows for messages nobody took (TOOL-8), answering a question by typing (TOOL-11 T11-15/16, already called in `send_message`), groups (ORG-13), scheduled work that waits for the chat (ORG-14).

## Today in Rust

- `send_message` always creates a run and cancels the sender's older queued ones. Nothing writes `steering_messages`.
- ORG-11: `run_create`, `send_routing::{active_runs, choose, add_steering}`. ORG-34: `thread_stop::cancel_thread_runs`, `run_stop::finish_stop`, `messaging_commands::is_stop_word`.

## Tables

`runs` (+ `routines.inChat`), `steering_messages` (`id, messageId, botId, userId, runId, originTrigger, claimedAt`, model columns; unique (`messageId`, `botId`)), `messages.runId`, `events`.

## Behaviour

Read after the thread lock: the bot's active runs in this thread with status, trigger, person, and `inChat` of their routine.

| Id | Rule | TS file:line |
|---|---|---|
| B1 | *Holds the chat*: ORG-11 H1 and H3, with trigger `user` and no channel. | TT:799-806 |
| B2 | *Can be joined* by the sender: ORG-11 H2. Another person's message never joins a run. | TT:105-116 |
| B3 | Choice among the holding runs: ORG-11 H4. | TT:807-810 |
| B4 | No holding run: a new run (ORG-11). | TT:851-904 |
| B5 | A holding run: **no** new run. One `steering_messages` row: message, bot, sender, `runId` = the run if B2, else null; `originTrigger` null. | TT:811-822 |
| B6 | The message's `runId` = the holding run only if its person is the sender, else null. The event has the same `runId` and **no** `runIds`. | TT:812-844 |
| B7 | The answer names the holding run in every case: its `taskId`, `runId`, `runIds: [id]`. | TT:849, 248-257 |
| B8 | *Stop by text*: the sender has at least one active run of this bot in the chat in front of them (any person's), the message has no picked quotes and no attachment, and its text is a stop word (B12). Then: no answer to a card (TOOL-11 is not called); the message is stored; a steering row as in B5 for the run chosen by B3 among **all** active runs; `cancel_thread_runs` with the note of ORG-34 S6 in the same transaction; after the commit `finish_stop`. Answer as B7. | TT:730-735, 799-801, 845-848, 1209-1212 |
| B9 | With an answered question (TOOL-11): the run that takes the answer also gets a steering row if the message has attachments and the run reads no history (`run_reads_thread_history` false), or if it has a picture with `imageHandling: "confirm"`. | TT:89-103, 764-776 |
| B10 | After the commit, when the message joined a run in `waiting_takeover`: the control request of that run is answered with `done`, so the bot goes on. Not for another person's run. A refusal (the request is gone) is ignored; any other failure is logged and the send still succeeds. | TT:1232-1236; `apps/api/src/threads/thread-takeover.ts:8-24` |
| B11 | Then the job of every named run that is `queued` or `waiting_takeover` is made sure of (`run_create::wake`). The signal `runs` is sent for joins too. | TT:87, 171-178, 1214, 1237 |
| B12 | Stop words: ORG-34 W1. | `packages/core/src/messaging/messaging-commands.ts:8-60` |
| B13 | A repeated send of a message that joined: the answer of the first (through `messages.runId`, else the event). If the message is still unclaimed and bound to a run, B10 runs again. If neither names a run (another person's run was busy), see the open point. | TT:194-239 |

## Access

As `threads/send`. The holding run may belong to another member of a shared chat; the answer names its id and task id, as in TS, and nothing else of it.

## Transactions and order

Space lock → thread → active runs → message → (answer or stop or steering or run) → event → commit. Runs are read **after** the thread lock: a run that ends takes the same lock (T5, TOOL-8), so either it ends first and the message starts a run, or the message's row is there when it ends. No message can fall between.

## Build steps

1. `send_message`: after the message is stored, branch. Keep public tasks (`public.is_some()`) on their present path.
2. `send_after_commit.rs`: B10, B11, called by this package and ORG-13. For B10 call the function behind `computers/…` that T2 connected for answering a control request; if T2 has none, keep a trait `TakeoverRelease` with a default that does nothing and say so in the report.

## Acceptance tests (`bins/api/tests/pg_send_busy.rs`)

1. One case through `threads/send` for each of `New`, `Join` and `Wait`. (B1 to B5)
2. Own running run: one steering row with its id, no new run, the event has `runId` and no `runIds`. (B5 to B7)
3. Another person's running run in a shared chat: row with null `runId`, message without `runId`; when the run ends (TOOL-8) a follow-up run of the **sender** starts with this message. (B2, B5, B6)
4. A routine's run with `inChat` false works: a new run starts at once. With true: the message waits. (B1)
5. A run waits for a question on a card of another person: the message starts its own run. (B1, TOOL-11)
6. Run ends and message arrives at the same moment, 50 rounds with two connections: every message has either its own run or a steering row taken by a follow-up. (order)
7. "stop", "Stop!", "¿stop?", "PRZESTAŃ", "please stop", "stop" with a file: cancelled or an ordinary message. The chat shows the note once. (B8, B12)
8. "stop" with nothing running: an ordinary message with a run. (B8)
9. Takeover wait: the run goes on after the send. (B10)
10. The same send twice while the bot works: one message, one row, equal answers. (B13)
11. Two sends of one person while a run works: two rows, taken in the order of their messages. (B5)

## Traps

- A queued run also holds the chat. So a second message before the worker starts joins the queued run; it is **not** replaced any more. Test 4 of ORG-11 changes: it now needs a queued run that does not hold the chat (`inChat` false). Change that test in this package and say so in the report.
- `steering_messages.id` has no default.

## Open points

- B13, last sentence: TS finds no receipt in that case and runs into the unique key of the nonce, which ends in an error. Decision here: the repeated send answers with the run that holds the chat now, or with a new run if none does. Record it in the report.
