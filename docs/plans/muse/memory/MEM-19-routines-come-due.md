# MEM-19 · A routine comes due: one run per occurrence, at the right time, in the right chat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-18 (`ends`, `home_chat`, `notice`, `write`), MEM-24 (`expand`) |
| Grade | **B**: the clock of all routines, with several workers. Deep review after the run. |
| Size | about 1,100 new lines without tests |
| Files you may create or edit | create `crates/db/src/routines/{coalesce,fire,skip}.rs`, `crates/core/src/routines/lateness.rs`, `bins/worker/src/routine_clock.rs`, `bins/worker/tests/pg_routine_clock.rs`; edit `crates/db/src/routines/claim.rs`, `crates/db/src/routine_claim.sql`, `bins/worker/src/routines.rs` (only `tick_routines_pg` and the `routine.wakeup` handler), `bins/worker/src/main.rs` (only the tick block at 205-230), `crates/db/src/worker_runs` claim module (only L2) |
| Shared lines | module lines in `crates/db/src/routines.rs`, `crates/core/src/routines/mod.rs`, the `bins/worker` crate root |

## Scope

Job `routine.wakeup` and the periodic claim: when an occurrence fires, is skipped, joined with a waiting run, or ends the routine; the lateness note. Watches: this package only stops them from firing as plain runs (W9); MEM-20 checks them. After the run: MEM-32.

## Today in Rust

- `RoutineRepository::claim_due` locks due rows with `SKIP LOCKED`, moves the date, writes task, run with nonce `routine-timer:<id>:<ISO>`, run job. Keep this transaction and its locks.
- It lacks W2 to W8, C1 to C5, F1 to F4. It only deactivates a routine that is past its end.
- The `routine.wakeup` handler reads an in-memory store. With Postgres it says "unknown routine; dropping".
- The tick is every 30 s with limit 25.

## Tables

`routines`, `bots`, `spaces`, `"user"."deactivatedAt"`, `threads`, `agent_skills`, `tasks` (`prompt` sealed with a new nonce each time), `runs` (`clientNonce`, `modelPinned`, `lateSince`, `leaseFence`), `attempts`, `external_effects`, `steering_messages`, `computer_execution_leases`, `events`, `rakazo_runs`, `rakazo_jobs`.

## Behaviour

RR = `/home/michel/projects/rakazo/packages/adapters/src/runs/assembly/run-routines.ts`, CO = `packages/adapters/src/routines/routine-coalescing.ts`, LA = `routine-lateness.ts`, E = `routine-end.ts` beside it.

### The clock

| Id | Rule | TS |
|---|---|---|
| W1 | The scan over `routines` is the clock. Tick every 5 s, limit 25, again at once when 25 were found. A `routine.wakeup` job only makes the tick run earlier: its handler checks `nextRunAt` against `scheduledFor` (milliseconds), calls the same claim for this one id, and acknowledges. A missing, late or doubled job changes nothing. `schedule_wakeup(queue, routine_id, at)` and `cancel_wakeup` (key `routine:<id>`) are the helpers for other packages. | RR 155-173; `packages/adapter-kit/src/background-jobs.ts:532-539` |
| W2 | Nothing fires and nothing changes while the space is paused or being deleted. | RR 158-172 |
| W3 | Occurrence later than the end: F1. | RR 173-176 |
| W4 | Owner's account deactivated, or no home chat (MEM-18 H1): the occurrence is **skipped**: next date as W6 (watch: now + its interval, 15 minutes when unreadable), no next date → inactive. | RR 176-191, 204-206 |
| W5 | Bot archived and the routine still active: `active` false, `nextRunAt` null, `"resumeOnRestore"` true. The claim query excludes archived bots, so this needs its own statement per tick. | RR 192-203 |
| W6 | Next date: one-time → null; crons → first occurrence after now that follows the slot; limited by the end (MEM-18 E1). No crons that can be read → the due run fires once and the routine becomes inactive. | RR 137-145, 227-235 |
| W7 | No next date only because of the end: the routine stays **active** with null. No next date for another reason: inactive. | RR 236-237, 256-261 |
| W8 | Prompt = the prompt read under the row lock, with the owner's skills expanded. Model = the three fields read under the same lock; `"modelPinned"` true when a model is set. | RR 238-242, 278-290; `packages/db/src` `routineRunModelPin` |
| W9 | A routine with a watch never goes through this path. Until MEM-20 is in main it is left due and logged once per routine. | RR 208-226 |

### Joining and skipping (only for crons that repeat)

| Id | Rule | TS |
|---|---|---|
| C1 | Lock order: thread row `FOR NO KEY UPDATE`, then runs. | CO 46-47 |
| C2 | Candidates: every condition of CO 49-74, oldest first, 100 per page by `(createdAt, id)`. The prompt is compared after decryption. A run with a live row in `computer_execution_leases` is left alone. | CO 48-124 |
| C3 | The oldest candidate is kept: it stands for this occurrence, no new run. The others become `cancelled` (`completedAt` now, `wakeAt` null, fence + 1), in both run tables; their tasks `cancelled`; event `run.cancelled` `{reason: "routine_coalesced", supersededByRunId}`. Each change repeats the conditions and the fence. | CO 125-165 |
| C4 | No candidate, but an active run of this routine, owner and chat with a timer nonce: no run for this occurrence. | RR 301-315 |
| C5 | The nonce already exists in the space: no run. | RR 316-321 |
| C6 | C3 wakes the kept run without replacing a job that still has attempts. C4 and C5 still move the date; if the routine is on its last occurrence, F2. | RR 355-373 |

### After the commit

| Id | Rule | TS |
|---|---|---|
| P1 | Order: thread signals of C3, run job, event `routine.fired` `{routineId, scheduledFor}` with the run id (not for a kept run), next wakeup. An error in an event is logged and does not stop the rest. | RR 366-402 |

### Ends

| Id | Rule | TS |
|---|---|---|
| F1 | Past its end: delete the routine when no run of it is active, under the same conditions as read; else only `nextRunAt` null. Deleted → signal `routines` and notice `ended` (MEM-18 N1). | E 165-196 |
| F2 | `delete_spent(routine, owner, one_shots)`: no next date, same owner, no active run, and either ended (MEM-18 E2) or, with `one_shots`, an inactive one-time routine that has run and has no webhook, GitHub, chat or email trigger. Conditions repeated in the `DELETE`. Ended → notice; one-time → only the signal. | E 105-163 |
| F4 | `delete_ended(run)` = F2 without one-time routines. MEM-32 calls it. | E 223-233 |

### Lateness

| Id | Rule | TS |
|---|---|---|
| L1 | Only a run with a timer nonce. Due date = the latest occurrence not after the start, found by the halving search of the cited lines, not by stepping. Late when at least 15 minutes passed since then. | LA 4-47 |
| L2 | Written once: at the first start of the run, together with `startedAt`, into `runs."lateSince"`. A failure to read the routine is ignored. | `packages/adapters/src/runs/lifecycle/run-attempt.ts:244-267` |
| L3 | The instruction text of the cited file, word for word, with both times in the routine's zone, is returned by `lateness::instruction`; TOOL-12 puts it in. | `packages/adapters/src/routines/routine-lateness.prompt.ts:4-14` |

## Access

No person calls this. Every statement carries the routine's space, bot and owner.

## Transactions and order

One transaction per routine, not one per batch: a routine that fails must not undo others. Order: space share → bot share → routine → thread → runs. Run job in the same transaction as today. Skills are read before the transaction, as in TS.

## Build steps

1. `lateness.rs` and tests. 2. Claim by id and claim by scan share one function. 3. `skip.rs` (W4, W5), `fire.rs`, `coalesce.rs`. 4. Ends. 5. Handler and tick. 6. L2.

## Acceptance tests

1. Two workers, 200 due routines, 20 rounds: one run per occurrence. 2. Wakeup job and scan at the same moment: one run. 3. Worker off for 3 hours, a routine every 10 minutes: one run, next date in the future. (W6) 4. Three queued runs with the same prompt, one with an attempt: the oldest without an attempt stays, one is cancelled with its event, the one with an attempt stays. 5. Same, but the prompt was edited in between: a new run. 6. A run waits for an answer: no new run, date moved. 7. Date set back by an edit to a slot that ran: no second run. (C5) 8. Last occurrence before the end: run, routine active with null. Past the end: deleted, one notice. With an active run: kept. 9. Deactivated owner: no run, date moves; activated again: runs. 10. Archived bot: W5. 11. Paused space for two days: nothing changes; resumed: one run. 12. Broken cron: one run, then inactive. 13. Skill in the prompt: the task holds its text, the routine does not. 14. Start 14:59 and 15:00 minutes late; every minute for a year: under 100 ms for L1. 15. A routine with a watch: no run.

## Traps

- `lastRunAt` changes also when the occurrence joins a waiting run.
- Comparing `nextRunAt` needs millisecond equality; the column has three digits.
- A tick of 5 s needs `routines_active_nextRunAt_idx`; check the plan of the query with `EXPLAIN` in a test.

## Open points

None.
