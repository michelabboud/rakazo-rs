# OPS-7 · Pausing a space, and letting it run again

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-3 (program), ORG-7 (`lock_space`), ORG-34 (`run_teardown` / `thread_stop`), TOOL-8 (follow-up run from waiting messages, T8-14 and T8-15), TOOL-1 (insert into the audit log), MEM-1 (`space_changes::publish`) |
| Grade | **C**: stops people's work. Ari or Opus writes tests 1–9 before the run; deep review |
| Size | 3 commands · about 600 new lines |
| Files you may create or edit | new `crates/db/src/space_pause.rs`, `bins/api/src/admin/space_pause.rs`, `bins/api/tests/pg_space_pause.rs`; edit `bins/api/src/admin/{mod,args}.rs` (three commands) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod space_pause;` |

## Scope

`rakazo_admin space pause|resume|status <space-id>`.

Not here: what each request, job and webhook does in a paused space. That is in the packages that own them (MEM-8 `hold_if_paused`, MEM-19, MEM-21, MSG-9, MSG-20, MTG-8, PAG-9).

## Today in Rust

- A member of a paused space already gets 403 `SPACE_PAUSED` "This space is paused" (`bins/api/src/auth_guard.rs:191-214`, 687), except on `spaces/list`.
- A worker stops a run whose space was paused: `crates/db/src/run_cancellation.rs` `cancel_ineligible_attempt` (125) with reason `space_paused`.
- `cancel_locked_thread_run` (52), `append_cancellation_event` (205), `notify_cancellation_event` (233) in the same file: use them, through ORG-34's `run_teardown` / `thread_stop` where it does the same.
- Nothing sets `spaces."pausedAt"`.

## Tables

`spaces` (`pausedAt`), `threads`, `runs`, `rakazo_runs`, `tasks`, `computer_execution_leases`, `events`, `steering_messages`, `messages`, the audit log.

## Behaviour

**D** = `packages/db/src/spaces/space-pause.ts`, **C** = `apps/api/src/cli/admin/space-pause.ts`.

### Library

| Id | Rule | TS |
|---|---|---|
| S1 | `set_paused(pool, space_id, paused) -> bool`: one transaction; first the space's exclusive work lock (the one ORG-7 takes), then `UPDATE … SET "pausedAt" = now() or NULL` only when the state differs. Returns whether it changed. The lock makes every transaction that checked the space a moment ago finish first. | D:26-44 |
| S2 | `cancel_paused_runs(pool, space_id) -> count`: read the distinct threads of runs of this space in `queued`, `leased`, `running`, `waiting_input`, `waiting_takeover` (use the constant of `run_cancellation.rs`); per thread one transaction with S3, retried on 40001 and 40P01. One slow thread does not keep back the event of another: announce each after its commit. If any run was cancelled, signal `runs` for the space. | D:46-79 |
| S3 | In a thread: lock the thread `FOR UPDATE`; read `pausedAt` again, empty → nothing happens in this thread; read the active runs again; cancel them in `runs`, `rakazo_runs` and `tasks`. | D:81-103 |
| S4 | The computer lease (`computer_execution_leases."expiresAt"` = the epoch) is ended at once only for runs without a living worker: status neither `leased` nor `running`, or no lease, or the lease has run out. A living worker gives its computer back itself. | D:104-114 |
| S5 | Per cancelled run one event `run.cancelled`, payload `{"reason":"space_paused"}`, and for a run with a living worker also `"workerStopsBy": "<leaseExpiresAt, ISO, UTC>"`. | D:115-131 |
| S6 | Then, for each cancelled run, free its unread handovers (ORG-15 uses the same rule when a person stops a run), and delete the transient events of these runs (ORG-34 `run_teardown` has the condition). Nothing that waited behind the runs is started. | D:132-137 |
| S7 | `queue_after_resume(pool, space_id) -> count`: rows of `steering_messages` with `"runId"` null whose message is in a thread of the space; for each pair of thread and bot one transaction: thread lock, then TOOL-8's follow-up function. Queue the job of each new run in the same transaction. | D:140-166 |
| S8 | `workers_stop_by(pool, space_id, paused_at)`: events `run.cancelled` of the space created since `paused_at` minus 1 hour; of those with reason `space_paused` the latest `workerStopsBy` that is still in the future; none → null. An event that cannot be read is an error, not "none". | D:168-207 |
| S9 | `active_run_count`: runs of the space in the states of S2. | D:209-212 |

### Commands

| Id | Rule | TS |
|---|---|---|
| C1 | Unknown space: `No Space has that id`, before anything is written. | C:34-41 |
| C2 | `pause`: S1 → audit `space.paused`, only if S1 changed something → S2, also when it was paused already → signal `runs` → S9 and S8. | C:48-74 |
| C3 | Text of `pause`, one line each: `Paused <name> (<id>). Stopped <n> runs.` (`Already paused …` when nothing changed; `1 run`) · `Runs in progress were stopped. Inbound chat messages, emails and webhooks are dropped until it resumes.` · with active runs: `<n> runs are still active: run this again.` · with S8: `Stopped runs may still write until <iso>.` · audit failed: `The audit log could not record this; the API log has the event.` | C:13-15, 56-73, 120-122 |
| C4 | JSON of `pause`: `spaceId`, `paused: true`, `changed`, `stoppedRuns`, `activeRuns`, `workersStopBy` (ISO or null). | C:65-72 |
| C5 | `resume`: S1 → audit `space.resumed` if changed → S7, always → signal `runs`. Text `Resumed <name> (<id>).` or `Not paused: <name> (<id>).`, plus the audit line. JSON `spaceId`, `paused: false`, `changed`. | C:76-89 |
| C6 | `status` writes nothing: `<name> (<id>) is paused since <iso>.` or `… is not paused.`; `<n> runs are active.` or `No runs are active.`; the line of S8. JSON `spaceId`, `paused`, `pausedAt`, `activeRuns`, `workersStopBy`. | C:91-109 |
| C7 | Audit entry: actor type `system`, label `operator`; the space's id; target type `space` with id and name. A failed entry does not undo the pause. | C:124-131 |

## Access

As OPS-3. The space lock is the only coordination with the running services.

## Transactions and order

S1 is its own transaction. S3 to S6 are one per thread, lock order thread → copy run → run → computer lease. Events are sent after the commit. S7 is one per pair. No transaction covers the whole space: with 5,000 chats that would hold every lock for minutes.

## Build steps

1. `space_pause.rs` with S1 to S9; runs are taken 1 thread at a time, in order of thread id. 2. The three commands. 3. Tests.

## Acceptance tests

TS cases: `apps/api/src/cli/admin/space-pause.postgres.test.ts`.
1. Pause with a queued, a running, a waiting and a finished run in three chats: three cancelled, exact events, the finished one untouched, both run tables agree. (S2–S5) 2. Pause twice: second time `changed` false, no second audit entry, zero runs. (C2) 3. A run inserted by a transaction that began before the pause: it is there when S2 looks, and is cancelled. (S1) 4. Resume between S2's read and the thread lock: nothing is cancelled there. (S3) 5. Running run with a living lease: computer lease stays, `workerStopsBy` is set; with a lease that ran out: ended, no date. (S4, S5) 6. Two waiting messages in two chats: resume makes two follow-up runs with jobs; a second resume makes none. (S7) 7. Unreadable event payload: `status` fails with exit 1. (S8) 8. 200 chats: pause ends all; a deadlock forced in one thread is tried again. (S2) 9. Exact texts and JSON of all three commands in both states. (C2–C6) 10. Event payloads of chats with sealed content read back open. (S5)

## Traps

- `pausedAt` is written with the database's clock here; `workerStopsBy` comes from the lease, also the database's. Compare both with `now()` in SQL, not with the program's clock.
- The trigger `refuse_runs_in_paused_space` refuses S7 while the space is still paused. S7 runs only after S1's commit.
- Event payloads are sealed for the space (`crates/auth/src/content_rows.rs`). Load the key ring once, before the first thread lock.

## Open points

None.
