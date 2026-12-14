# ORG-32 · The next run that waits for a bot's computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-43 (computer leases and `release`), ORG-11 (`run_create::wake`), ORG-14 (the place in `dispatch.rs` after a run ended) |
| Grade | **B** (two workers, one queue). Deep review after the run |
| Size | 0 procedures · about 350 new lines without tests |
| Files you may create or edit | create `crates/db/src/computer_wait.rs`, `bins/worker/tests/pg_computer_wait.rs`; edit `bins/worker/src/run_computer/release.rs` (one call after the lease is released), `bins/worker/src/run_turn/start.rs` (only the answer "busy" at the start of a run) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod computer_wait;` |

**RL** = `packages/adapters/src/runs/lifecycle/run-lifecycle.ts`, **RA** = `packages/adapters/src/runs/lifecycle/run-attempt.ts`.

## Scope

A bot uses its computer for one run at a time. A run that finds it held at its start goes back to the queue without a timer. The run that releases the computer starts the next one.

Not in it: waiting inside a running tool call (TOOL-43 T43-6), waiting for a busy chat (ORG-14), updates and the sleep of a computer.

There is **no** limit on how many runs a person or a bot may have at the same time, in TS neither. Do not add one.

## Today in Rust

`handle_run_continue` (`bins/worker/src/dispatch.rs` 466) runs every due run. Before TOOL-43 no run needs a computer. `crates/core/src/runs/run_state.rs` has `PERSON_RUN_TRIGGERS` (65): `user`, `follow_up`, `reaction`, `messaging`.

## Tables

`runs` (`status`, `trigger`, `wakeAt`, `createdAt`, `leaseOwner`, `leaseExpiresAt`, `leaseFence`, `checkpoint`), `rakazo_runs`, `rakazo_jobs`, `computer_execution_leases` (`computerId`, `botId`, `runId`, `expiresAt`), `attempts`.

## Behaviour: going back to the queue

| Id | Rule | TS |
|---|---|---|
| B1 | Only when a run needs the computer at its start (it goes on after a person had the screen) and TOOL-43 answers busy. | RA:215-228 |
| B2 | *Held by another run*: a row in `computer_execution_leases` for this computer and bot, `runId` another one, `expiresAt` later than now. Then the run becomes `queued` with `wakeAt` = now, and **no** job is written: the release starts it. | RA:229-248; RL:317-318 |
| B3 | Busy for another reason (maintenance, the computer is being suspended): nobody will release it. `wakeAt` = now + min(10 s, 250 ms · 2^min(max(fence − 1, 0), 5)), and a job at that time. | RA:228; RL:308-318 |
| B4 | The write is bound to run id, `running`, lease owner and lease fence, and clears owner and lease end. No row changed: the run was cancelled or taken over; do nothing more, write no job. | RL:311-355 |
| B5 | A saved state that tells how a takeover ended stays. A run that was held for a takeover and has no such state goes back to `waiting_takeover`, not to `queued`; its `wakeAt` is null in case B2. | RL:290-306, 322-352 |
| B6 | Waiting is no failure: the attempt does not count towards giving up, there is no error text and no notice. | RL:222-237, 558-623 |

## Behaviour: starting the next one (`start_next`)

| Id | Rule | TS |
|---|---|---|
| N1 | Candidates: runs of the same bot, `queued`, not the releasing run, `wakeAt` null or not later than now. A run that waits after a failure has a later `wakeAt` and keeps its delay. | RL:259-269 |
| N2 | First the oldest (`createdAt`, then `id`) whose trigger is in `PERSON_RUN_TRIGGERS`; if there is none, the oldest of all. | RL:270-278 |
| N3 | Exactly one run is started: `run_create::wake` writes its job `run.continue`, key `run:<id>`, due now. The run's row is not changed. A job that a worker already holds is left alone. | RL:279; `packages/adapters/src/runs/wakeups/wake-run.ts` |
| N4 | Place: at the end of an attempt, after the screen was released, the lease was released and a routine's computer was given its time to sleep; before `after_run` of ORG-14. | RL:649-679 |
| N5 | Not when the run keeps the computer (a person has the screen), not when the worker is shutting down, and not when the run was handed back after the database was away: it keeps its turn. | RL:649, 662-664 |
| N6 | A failure is logged as "start next waiting run" and changes nothing for the run that ended. | RL:665-667 |

The chosen run may itself have to wait for its chat (ORG-14). That is fine: ORG-14 puts it back, and the end of the run it waits for wakes it.

## Access

None by a person. Candidates are limited by the bot's id, which comes from the run's row.

## Transactions and order

B2 to B5: one transaction, run row, copy, job. N1 to N3: one read and one insert in a short transaction on the pool, after the release was committed. Never before it, or the started run finds the computer held once more.

A run parked by B2 in the moment in which the other run releases: the release sees no candidate, and the parked run has no job. Therefore B2 looks for the holder **again after its commit**; if it is gone, `wake` the run at once. TOOL-14 T14-6 finds a run without a job within 30 seconds in any case.

## Build steps

1. `computer_wait.rs`: `held_by_another(conn, computer_id, bot_id, run_id) -> Result<bool, _>`, `park(pool, &LeasedRun, Park::{UntilReleased, Until(DateTime<Utc>)}) -> Result<bool, _>`, `start_next(pool, bot_id, released_by) -> Result<Option<String>, _>`, `pub fn retry_delay(fence: i64) -> Duration`.
2. `run_turn/start.rs`: B1 to B6 for the answer "busy" of TOOL-43.
3. `run_computer/release.rs`: N4 to N6.

## Acceptance tests (`bins/worker/tests/pg_computer_wait.rs`)

1. Queue with a routine's run from yesterday, two runs of persons and one that waits after a failure: the older of the persons' runs gets a job, the others none. (N1 to N3)
2. Only background runs: the oldest. Only the releasing run: none. Runs of another bot: none. (N1, N2)
3. Run A holds the computer, run B goes on after a takeover: B is `queued` in both tables with `wakeAt` now and without a job; A ends; B has a job and runs. (B2, N3)
4. The release falls between the read and the write of B2, 50 rounds with two connections: B always ends up with a job. (order)
5. Computer in maintenance: a job at the delay of B3; fences 1, 2, 6, 40 give 250 ms, 500 ms, 8 s, 8 s. (B3)
6. B was cancelled while it was parked: nothing is written. (B4)
7. A saved state "answered" survives B2; a held run without one is `waiting_takeover`. (B5)
8. Parked 30 times: the run is not given up and no notice was written. (B6)
9. The worker shuts down, and a person has the screen: no run is started. (N5)
10. The insert of the job fails: the run that ended is still `completed`. (N6)

TypeScript: `packages/adapters/src/runs/lifecycle/run-lifecycle.test.ts` 52 to 160, `run-wakeup.postgres.test.ts`, `computer-lifecycle.postgres.test.ts`.

## Traps

- Compare `wakeAt` with the database's clock, the one that wrote it.
- Set `createdAt` in tests explicitly; the host's clock can step back.
- 2^5 · 250 ms is 8 s: the limit of 10 s in B3 is never reached. Keep both numbers as TS has them.

## Open points

- If TOOL-43 parks such a run itself when it lands, move that code here instead of adding a second one.
