# MEM-32 · After a routine's run: try again, wait longer, pause, clean up

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-19, TOOL-8 (end of a run, notifications); TOOL-14 for the two sweeps |
| Grade | **B**: jobs and state that several runs change at once |
| Size | 1 job, 2 sweeps, 5 functions; about 850 new lines without tests |
| Files you may create or edit | create `crates/db/src/routines/{retry,backoff,failure_pause}.rs`, `bins/worker/src/routine_outcome.rs`, `bins/worker/src/sweeps/routines.rs`, `bins/worker/tests/pg_routine_outcome.rs`; edit `bins/worker/src/routines.rs` (register the job), `bins/worker/src/run_failure.rs` and the completion path of TOOL-8 (only the calls of H1 and H2) |
| Shared lines | `bins/worker/src/sweeps/mod.rs`: one line between `// areas:start` and `// areas:end`; module lines |

## Scope

Job `routine.retry`; the retry notice when that job gave up; back-off after a refused account; pause after five equal failures; removal of ended routines. Callers: TOOL-8 (H1, H2), TOOL-39 T39-22 (H3), MOD-4 and MOD-6 C13 (B6), MEM-25 (P5).

## Today in Rust

Nothing. `bins/worker/src/cleanup.rs:343` keeps exhausted `routine.retry` rows from being pruned, which R6 needs. TOOL-8 says these functions are in `routines.rs`; they are here.

## Tables

`routines` (`accountFailures`, `failurePausedAt`, `failurePaused`, `nextRunAt`, `active`), `runs` (`retryOfRunId`), `tasks`, `events`, `messages`, `rakazo_runs`, `rakazo_jobs`.

## Behaviour

RR = `/home/michel/projects/rakazo/packages/adapters/src/runs/assembly/run-routines.ts`, BO = `packages/adapters/src/routines/routine-backoff.ts`, FP = `routine-failure-pause.ts`, E = `routine-end.ts` beside it, RF = `packages/adapters/src/runs/lifecycle/run-fail.ts`.

### Who calls what

| Id | Rule | TS |
|---|---|---|
| H1 | A routine's run **completed**: B5, then MEM-19 F2 with one-time routines. A turn that stopped because of repeated calls: B5 only. | `run-complete.ts:205-213`; `run-turn-tools.ts:236-238` |
| H2 | A routine's run **failed**, after the commit of the failure, in this order: B1 when the run used a connection of its own and the error is an account refusal, or the computer allowance is used up, or the computer provider's account is unusable → R1 → when no follow-up run and no retry: MEM-19 F4 → when no retry and (own connection and a transient, account or output error of the model, or the allowance is used up): P1 → failure notification only when there is no follow-up and no retry. | RF 245-305 |
| H3 | A run that fails before the model starts: B1 and P1 as at the cited lines. | `run-assembly-capabilities.ts:164-183` |

### One retry

| Id | Rule | TS |
|---|---|---|
| R1 | Only trigger `routine`, with a routine, not itself a retry, and a **transient** model error. No tool was called (`agent.tool.called` events of the run: 0) and no bot message of the run exists. The next date is not within 30 minutes after now + 12 minutes. Then job `routine.retry` `{runId}` for now + 12 minutes, key `routine.retry:<run id>`. Any error here: logged, no retry. | RR 48-112 |
| R2 | Job: run is failed, of a routine, no retry itself; space live; no later run of the routine. Otherwise done without a word. | RR 428-455 |
| R3 | Given up with the failure notification and MEM-19 F4: next date within 30 minutes from now; routine gone or has another owner; switched off and not one-time; bot archived; task gone; the chat is no longer the bot's or an open group's with the bot. | RR 456-483, 505-521, 559-567 |
| R4 | Otherwise one transaction: space share → routine lock with the same state as read → no later run → task and run copied: same chat, person, prompt, model fields when pinned; `retryOfRunId` set, no nonce. | RR 484-554 |
| R5 | One retry per run: unique index `runs_retryOfRunId_key`. Insert with `ON CONFLICT ("retryOfRunId") DO NOTHING`; no row: roll back, so that the copied task goes too, and finish without a word. | RR 555-558 |
| R6 | A `routine.retry` job without attempts left: the sweep (every 30 s, 20 rows by id with a cursor that wraps, 4 at once) sends the notification of R3 unless a later run exists, then deletes the job row if it did not change. | RR 404-426; `packages/adapters/src/runs/wakeups/wakeup.ts:660-716` |

### Back-off

| Id | Rule | TS |
|---|---|---|
| B1 | Account refusal: error kinds `auth`, `access`, `key`, `credit`, `spending`, `model`. With a reset time: that time. Without one: only when the error names no period. | BO 34-58 |
| B2 | Only the routine's owner's run counts. Every change is made under the routine's row lock. | BO 18-23, 161-193 |
| B3 | `accountFailures` + 1. Gap: 5 minutes, doubled per failure, at most 24 h; or until the reset, at most 24 h. | BO 8-10, 60-65, 74-88 |
| B4 | Next date earlier than the end of the gap → crons: first occurrence after the gap; watch: the end of the gap. Inactive or without a date: only the counter. | BO 89-95 |
| B5 | After a success: counter 0; crons: next occurrence from now if that is earlier than the stored date. Skip the lock when the counter is 0. | BO 98-129 |
| B6 | `release(user)`: the same for all held routines of a person after they saved a model connection; a watch is due now. | BO 131-159 |
| B7 | Signal `routines` and `schedule_wakeup` after the commit; a failure is logged only. | BO 194-201 |

### Pause after equal failures

| Id | Rule | TS |
|---|---|---|
| P1 | The last 5 finished runs (completed or failed, trigger `routine`, the owner's, created after `failurePausedAt`) all failed with the same cause. Cause = kind of the error, else its summary. A server error as the last one never pauses. Cancelled runs do not count. | FP 7-13, 21-75 |
| P2 | Look first without a lock, then again under the routine's lock; then `active` false, `nextRunAt` null, `failurePausedAt` now, `failurePaused` true. | FP 82-104 |
| P3 | Signal, then a message of the bot in the home chat: `I paused the **<name>** routine because its last 5 runs failed: <summary>` + blank line + `Reply here and I'll help fix it.` | FP 105-126 |
| P4 | Text of error kinds and summaries: the normalizer TOOL-8 uses. | `packages/core/src/runs/` `normalizeRunError` |
| P5 | `paused_run_errors(routines)`: for each inactive routine with `failurePaused`, the summary of its last finished run if that failed. | FP 128-150 |

### Sweep

| Id | Rule | TS |
|---|---|---|
| S1 | Routines that are active, without a next date, with an end, without an active run and without a run changed in the last hour: MEM-19 F4. At most 50 per pass. | E 235-261 |

## Access

No person calls this.

## Transactions and order

Never hold the routine's lock while sending a message or a notification. The run's own transaction is finished before H1 and H2 begin; a crash in between loses at most a back-off step or a notice, and S1 removes the routine later.

## Build steps

1. `backoff.rs` with a pure `next(schedule, now, reset)`. 2. `failure_pause.rs`. 3. `retry.rs` and the job. 4. `routine_outcome.rs` with `on_completed`, `on_failed`, `on_failed_before_model`. 5. Sweeps. 6. Calls.

## Acceptance tests

1. Transient error without output: one job 12 minutes ahead; with one tool call or one message: none. 2. The job delivered twice at once: one retry run. 3. Each case of R3: one notification, no run. 4. A retry that fails: no second retry, a notification. 5. 1, 2, 3, 12 refusals: 5, 10, 20 minutes, 24 hours; reset in 3 days: 24 hours. 6. Success after a hold of 4 hours: the next cron date. 7. A member's test run fails: the owner's counter stays. 8. Two failures at once: counter + 2. 9. Five equal failures: one pause, one message; four and one of another kind: none; a cancelled one in between: still a pause. 10. Switched on again: one more failure does not pause. 11. The deployment's own key is refused: no back-off. 12. Exhausted job: notification once, row gone; notification fails: row stays, the next row is handled. 13. Ended routine whose worker died: removed after an hour. 14. B6 for a cron routine and a watch.

## Traps

- "No retry" means R1 did not queue one, not that the job failed later.
- `accountFailures` is not reset by turning the routine on.
- The order in H2 decides whether a person gets one message or three.

## Open points

None.
