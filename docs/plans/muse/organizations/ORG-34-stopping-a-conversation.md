# ORG-34 · Stopping the runs of a conversation (shared function)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (`crates/db/src/run_settlement/cancellation.rs`), T2 (computers on PostgreSQL), MEM-1 (`space_changes`). Run it **early** |
| Used by | ORG-6, 7, 9, 10, 12, 13, 15, 22, 30, 33, MSG-10 (STOP from a phone), OPS-7. None of them writes a second stop |
| Grade | **B** (ends running work, two writers on one run). Deep review after the run |
| Size | no procedure; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/run_teardown.rs`, `crates/db/src/thread_stop.rs`, `crates/core/src/messaging_commands.rs`, `bins/api/src/run_stop.rs`, `bins/api/tests/pg_conversation_stop.rs`; edit `bins/api/src/rpc_computer2.rs` (three methods of the trait `ComputerSupervisor` and their two implementations) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_teardown;` `pub mod thread_stop;` · `crates/core/src/lib.rs`: `pub mod messaging_commands;` · `bins/api/src/lib.rs`: `mod run_stop;` |

**ST** = `apps/api/src/threads/thread-stop.ts`, **CI** = `packages/adapters/src/computers/computer-idle.ts`, **G** = `packages/db/src/spaces/groups.ts`.

## Scope

1. Cancelling runs in the caller's transaction and remembering which computers they used.
2. The stop of a whole chat or of one helper, with its events and notes.
3. Ending the work on those computers after the commit.
4. Which text means "stop".

Not in it: the procedures `threads/stop`, `stopHelper`, `retry` (ORG-15); archive and removal (ORG-10, 22, 7); the words YES, NO and LEAVE (MSG-10 adds them to `messaging_commands.rs`); the card of a stopped helper (TOOL-23).

## Today in Rust

- `run_settlement/cancellation.rs`: `cancel_locked_thread_run(conn, run_id, thread_id, space_id, bot_id)` settles one run in `runs`, `rakazo_runs`, task, attempt, lease, approvals and saved turn. The caller holds the thread row. Use it for every run; write no second settlement. `append_cancellation_event`, `notify_cancellation_event` exist there. `rakazo_db::CANCEL_JOB_SQL` deletes a job by its key; the key of a run is `run:<id>`.
- `rakazo_adapters::computers::SandboxProvider` has `cancel_run_work`, `release_screen` and `destroy`; `ComputerSupervisor` in `rpc_computer2.rs` (from line 243) does not offer them. `HttpComputerSupervisor::{boot, stop}` show how one is passed through.
- `crates/core/src/runs/run_state.rs`: `BACKGROUND_HELPER_TRIGGER` (271), `ACTIVE_RUN_STATUSES` (25).
- `routines/stopRun` works already (`bins/api/src/routine_conversations.rs`); leave it.

## Tables

`threads`, `runs`, `tasks`, `attempts`, `rakazo_runs`, `rakazo_jobs`, `steering_messages`, `messages`, `events`, `routines` (`name`), `computer_execution_leases` (`computerId`, `botId`, `runId`, `fence`, `expiresAt`), `computers` (`homeKey`, `kind`, `providerRef`).

## Behaviour: cancelling

| Id | Rule | TS file:line |
|---|---|---|
| T1 | *Runs of a conversation* = runs with this `threadId`, and runs with the helper trigger whose source message is in this thread. A routine's run that works beside its chat (`inChat` false) is one of them. Active = `queued`, `leased`, `running`, `waiting_input`, `waiting_takeover`. | `packages/db/src/runs/cancel-runs.ts:49-54`; G:496-501 |
| T2 | Each active run is cancelled; one that finished meanwhile keeps its result and is not in the answer. | `cancel-runs.ts:5-47` |
| T3 | *After* cancelling, still in the transaction: read the computer leases of the cancelled runs, expired ones too, with computer id, home key, kind, provider reference, bot, run, fence. | ST:124-138; G:231-263, 580-582 |
| T4 | `stop_runs` after the commit: signal `runs` for the space; delete the jobs `run:<id>`; for each computer with a provider reference: cancel the run's work, then release its screen, as the run (bot, run id, screen lease of that fence); last, set the leases of those runs to the epoch (`expiresAt` = 1970-01-01). Failures are logged, never returned. | ST:212-281; CI:280-330 |
| T5 | A lease is not deleted but expired: the next holder must get a higher fence. | `packages/db/src/computers/computers.ts:385-394` |

## Behaviour: stopping a chat (`cancel_thread_runs`)

| Id | Rule | TS |
|---|---|---|
| S1 | Scope `All`: every active run of T1, whoever asked for it. Scope `HelperOf(message id)`: only active helper runs whose `sourceMessageId` is that message and is in this thread. | ST:82-113 |
| S2 | The state of ended runs is cleared as in TOOL-8 T8-16 (saved turn, run secrets, effects behind open cards → `denied`). `cancel_locked_thread_run` does it once TOOL-8 is in main. | ST:115 |
| S3 | `All` deletes the waiting messages (`steering_messages`) of the given bots whose message is in this thread. `HelperOf` does not. | ST:116-123 |
| S4 | One event `run.cancelled` with `{}` for each cancelled run **of this thread**; none for a helper in its own thread. | ST:139-157 |
| S5 | For every different routine among the cancelled runs (trigger `routine` with a routine): a system message by that run's bot with one block `{"kind":"meta","text":"Stopped the routine \"<name>\"."}` and its event `thread.message.created` with `{messageId, role:"system", blocks}`. | ST:31-33, 158-192 |
| S6 | Only when the caller asks for a note: one more such message "Stopped. Anything already done stays done." by the bot the caller names, if at least one cancelled run was not a routine's. | ST:29, 172-174 |
| S7 | The short-lived events of the cancelled runs are deleted (`thread.progress`, and `thread.meta` with exactly `{"activity":{"thinking":true}}` or `false`), after S4 and S5 were written, so the newest number stays the highest. | ST:139-142, 193-200; `packages/db/src/threads/events.ts:116-125` |
| S8 | `finish_stop` after the commit: notify the thread if an event was written; the hook of S9; `stop_runs`. | ST:212-281 |
| S9 | For each stopped helper the hook `HelperOutcome::stopped(run)`: a trait with an empty default, filled by TOOL-23. A failure is logged. | ST:233-237 |

## Behaviour: the word

| Id | Rule | TS |
|---|---|---|
| W1 | Trim, upper case, inner white space to one blank, leading `¡` `¿` removed, trailing `. ! ? … 。 ！ ？ ।` removed, trim; then exactly one of the list at the cited line. | `packages/core/src/messaging/messaging-commands.ts:8-60` |

## Access

None of its own. The caller has decided who may stop; the doc comments say so.

## Transactions and order

The caller's transaction. Thread `FOR UPDATE` → threads of helper runs, by id → runs by id. Messages and events take their numbers from the same counters, so S4 to S6 come before S7. No network inside a transaction. `stop_runs` runs side by side over the computers, at most 15 seconds each.

## Build steps

1. `crates/db/src/run_teardown.rs`:
   ```rust
   pub struct StoppedWork { pub run_ids: Vec<String>, pub computers: Vec<ComputerUse> }
   pub async fn active_conversation_runs(tx, thread_id, bots: Option<&[String]>) -> Result<Vec<RunRef>, sqlx::Error>   // T1; locks the helpers' threads
   pub async fn cancel_runs(tx, runs: &[RunRef]) -> Result<StoppedWork, sqlx::Error>   // T2 + T3
   pub async fn delete_transient_events(tx, run_ids: &[String]) -> Result<(), sqlx::Error>   // S7
   pub async fn expire_leases(pool, run_ids: &[String]) -> Result<(), sqlx::Error>      // T5
   ```
2. `ComputerSupervisor`: add `cancel_run_work(&SupervisorCall, computer_id, run_id)`, `release_screen(&SupervisorCall, cancel_run_work: bool)`, `destroy(&SupervisorCall)`, with default bodies that answer `Unavailable`; implement them in `HttpComputerSupervisor` and record them in `FakeSupervisor`.
3. `bins/api/src/run_stop.rs`: `pub(crate) async fn stop_runs(pool, supervisor, space_id, user_id, &StoppedWork)` and `pub(crate) async fn finish_stop(deps, space_id, user_id, thread_id, ThreadStop)`.
4. `crates/db/src/thread_stop.rs`: `pub async fn cancel_thread_runs(tx, target: &StopTarget, scope: StopScope, note_bot: Option<&str>) -> Result<ThreadStop, _>` with `StopTarget { space_id, thread_id, bot_ids }`, `StopScope::{All, HelperOf(&str)}`, `ThreadStop { work: StoppedWork, event_seq: Option<i32>, stopped_helpers: Vec<RunRef> }`. It takes the thread lock itself; taking it twice in one transaction does no harm.
5. `crates/core/src/messaging_commands.rs`: `pub fn is_stop_word(text: &str) -> bool`, `pub const STOPPED_NOTE`.

## Acceptance tests (`bins/api/tests/pg_conversation_stop.rs`)

1. A chat with a queued, a running and a waiting run, a routine's run beside the chat, and one helper: all `cancelled` in both tables, saved turn and waiting approval closed, jobs gone; events only for the runs of this thread. (T1, T2, S1, S4)
2. The fake supervisor saw `cancel_run_work`, then `release_screen` for the running one; its lease is at the epoch and its fence kept. (T3 to T5)
3. A run that finishes between the read and the cancel keeps `completed`. Stop while the worker finishes the run, 30 rounds: either `completed` with its reply or `cancelled`, both tables agree, no deadlock. (T2)
4. A run of the same bot in its own other chat: untouched. (T1)
5. Waiting messages of the bot in this thread are gone, those of another thread stay; with `HelperOf` all stay. (S3)
6. Two runs of one routine: one note. With a note asked for and only routine runs: no second note. (S5, S6)
7. Newest event number after the stop is higher than every number given out before. (S7)
8. Nothing running: empty answer, no row written, no notice. (S1, S8)
9. One computer does not answer: the other is stopped, both leases are expired, the call returns. (T4)
10. Pure: "stop", "Stop!", "¿stop?", "PRZESTAŃ" yes; "please stop", "" no. (W1)

## Traps

- Reading the leases before cancelling misses a computer that a run takes in between.
- `cancel_locked_thread_run` answers false for a run that already ended: no event, not in the list.

## Open points

None.
