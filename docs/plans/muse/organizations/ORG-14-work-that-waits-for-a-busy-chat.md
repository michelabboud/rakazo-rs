# ORG-14 · Scheduled work and bots' messages wait for a busy chat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (claim, settlement), ORG-11, TOOL-8 (follow-up run), TOOL-10 (a running turn reads waiting messages) |
| Grade | **B** (claim order, two workers). Deep review after the run |
| Size | 0 procedures · about 500 new lines without tests |
| Files you may create or edit | create `crates/db/src/chat_wait.rs`, `bins/worker/src/chat_wait.rs`, `bins/worker/tests/pg_chat_wait.rs`; edit `bins/worker/src/dispatch.rs` (only: one call before the claim, one after a run ended) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod chat_wait;` · `bins/worker/src/lib.rs` (or `main.rs`): `mod chat_wait;` |

**CW** = `packages/adapters/src/runs/lifecycle/chat-wait.ts`, **TS** = `packages/db/src/threads/thread-steering.ts`.

## Scope

In the worker, between taking the job `run.continue` and taking the run: may a run that was not asked for by a person start now, or is its bot busy in this chat? Handing a scheduled task to the run that works. Starting waiting runs when the chat is free.

Not in it: a person's message to a busy bot (ORG-12), the send of a bot to another bot (MSG-27 writes the run; this package makes it wait), a run that waits for its bot's computer (ORG-32).

## Today in Rust

- `handle_run_continue` (`bins/worker/src/dispatch.rs` 466) claims every due run at once. Two runs of one bot can work in one chat at the same time.
- `rakazo_db::public_tasks::defer_public_follow_up(pool, job, run_id)` is called before the claim and answers "put the job back for later" (`HandlerOutcome::Deferred`). Build this check the same way, beside it.
- `crates/core/src/runs/run_state.rs`: `CHAT_WAITING_RUN_TRIGGERS` (55), `PERSON_RUN_TRIGGERS` (65), `is_app_connection_follow_up` (80), `APP_CONNECTION_FOLLOW_UP_NONCE_PREFIX` (51), `is_conversational_run` (350), `BACKGROUND_RUN_TRIGGERS` (61), `HELPER_RESULT_TRIGGER` (274).

## Tables

`runs` (`trigger, clientNonce, status, startedAt, wakeAt, createdAt, routineId, retryOfRunId`), `routines` (`name`, `inChat`, `watch`), `tasks`, `attempts`, `messages`, `steering_messages`, `events`, `rakazo_runs`, `rakazo_jobs` (`run_at`).

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| W1 | *Waits for its chat*: a run that has not started (`startedAt` null) with trigger `routine` or `bot_message`, or a `follow_up` whose nonce begins with `app-connected:`. Every other run starts as today. | CW:35-43 |
| W2 | A routine's run whose routine has `inChat = false` never waits. A routine run without a routine (a check-in) waits. | CW:53-60 |
| W3 | *Busy* = another run of the same bot and thread in a queue-holding status, that holds the chat (ORG-11 H1, the `inChat` part), and that (a) has started, or (b) is not `queued`, or (c) is due (`wakeAt` null or past) and was created earlier (ties by id), or is a person's turn (triggers `PERSON_RUN_TRIGGERS`, but not a follow-up with the prefix of W1). | CW:62-98 |
| W4 | The check and the claim must see the same state: take the thread row `FOR NO KEY UPDATE`, check W3, and claim in that transaction. A person's send takes the same row, so either its run is seen or it sees ours. | `run-lifecycle.ts:441-479` |
| W5 | Busy: the run stays `queued`, its job is put back with `run_at` = `createdAt` + 5 minutes; if that is past, now + 5 minutes. The attempt of the job is not counted. Then W3 is checked once more; if the chat is free by now, the job is due now. | CW:105-158 |
| W6 | A run with trigger `routine`, still busy at or after `createdAt` + 5 minutes: try W7. Not if its prompt contains the text that starts a watch note (constant at the cited line). A `bot_message` never hands over: its reply goes back to the asking bot. | CW:123-151; `packages/adapters/src/routines/routine-watch.prompt.ts:5` |
| W7 | Handover, one transaction, thread row `FOR UPDATE`. Only if the queued run has a routine with `watch` null. The taker: a run of the same thread, bot **and person**, `running`, `startedAt` set, newest first, conversational trigger, not `helper_result` and not a background trigger; its source message is missing, or readable and without a `channel_message` block. None: no handover, W5. | TS:477-525, 468-469 |
| W8 | The queued run ends: only if still `queued`, never started, without a lease: `completed`, `startedAt` = `completedAt` = now, `wakeAt` null; task `completed`; the copy too. Otherwise nothing is written. | TS:526-532 |
| W9 | A hidden message in the thread: role `user`, no author, blocks `[{"kind":"delivery"},{"kind":"text","text":T}]`, `runId` = the taker. The ended run's `sourceMessageId` = this message. A steering row: bot, person, `runId` = the taker, `originTrigger` `routine`. | TS:533-550 |
| W10 | T = `Your scheduled task "<name>" came due. Do it now:\n\n<prompt>`, without a name `A scheduled task came due. Do it now:\n\n<prompt>`. | `packages/adapters/src/routines/routine-conversation.prompt.ts:5-8` |
| W11 | Events: `thread.message.created` (run = taker, `{messageId, role, blocks}`), then `run.completed` (run = the ended one, `{}`). After the commit: notify, signal `runs`, one log line `routine.handed_to_working_run` with both ids. | TS:551-569; CW:138-148 |
| W12 | When a run stopped working on its chat (ended, waits for a person, or was given up): every run of this bot and thread that is `queued`, never started, without an attempt, not a retry, and is either W1 with trigger `routine`/`bot_message` (routine null or `inChat`) and waiting, or an app-connection follow-up, gets its job due now, in the order `createdAt, id`. Not when the worker itself is shutting down. A failure is logged. | CW:161-192; `run-lifecycle.ts:669-679` |

"Waiting" in W12 is `wakeAt > now` in TS. In Rust the time of the next look is `rakazo_jobs.run_at`; use the job row with key `run:<id>`. Write `runs.wakeAt` too, so that a TS worker on the same database sees it.

## Access

None by a person. The taker of W7 has the same person, because a run acts with its person's accounts.

## Transactions and order

Space lock shared (ORG-11 C10) → thread → run → copy. The job row last. Never hold the thread row while a model or a computer is called.

## Build steps

1. `crates/db/src/chat_wait.rs`: `pub async fn claim_waits(conn, run_id) -> Result<Wait, _>` with `Wait::{Free, Busy { created_at, routine: bool }, NotApplicable}`; `hand_over(pool, ring, run_id) -> Result<Option<HandedOver>, _>`; `wake_waiting(pool, bot_id, thread_id, except_run) -> Result<u64, _>`. One SQL text for W3, used by both callers.
2. Let the claim of T5 (`LockedRun::start` through `lease::claim`) run in the same transaction as the check. If its signature does not allow a check inside, add an optional closure there rather than a second claim.
3. `bins/worker/src/chat_wait.rs`: `before_claim(...) -> Option<HandlerOutcome>` and `after_run(...)`.

## Acceptance tests (`bins/worker/tests/pg_chat_wait.rs`)

1. Table of W1 to W3: trigger, started, `inChat`, age, person's turn, other thread, other bot.
2. A routine is due while a person's run works: the job comes back for `createdAt` + 5 minutes, attempts unchanged, the run stays `queued` in both tables. (W5)
3. The person's run ends: the routine starts at once. (W12)
4. Five minutes later, still busy: handover; the taker gets the steering row; the routine's run is `completed` in both tables. (W6 to W11)
5. The same with a taker of another person, a paused taker, a watching routine, a `bot_message` run: no handover, waits again. (W6, W7)
6. A person's message and a due routine at the same moment, 50 rounds: never two runs of the bot working in the chat at once. (W4)
7. Two workers take the same job of a waiting run: one outcome, one job. (W5)
8. The taker ends before it reads the handed task: TOOL-8 starts a run for it with trigger `routine`. (W9)

## Traps

- Set `createdAt` in tests explicitly; do not sleep. The host's clock can step back.
- `Deferred` must not raise the attempt count, or a routine is dropped after 25 looks.

## Open points

None.
