# TOOL-14 · One worker does the repeating sweeps; work that is stuck is reported and ended

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (`rakazo_db::leases`), T5, TOOL-8 (ending a run, notices), TOOL-13 (stop order) |
| Grade | B. Deep review after the run. |
| Size | about 1,150 new lines |
| Files you may create or edit | new: `bins/worker/src/sweeps/{mod,leader,queued_runs,stuck,control}.rs`, `crates/core/src/stuck_work.rs`, `crates/db/src/stuck_runs.rs`, `bins/worker/tests/pg_sweeps.rs`; edit: `bins/worker/src/{main,run_failure}.rs` |
| Shared lines | `crates/core/src/lib.rs`, `crates/db/src/lib.rs`, `bins/worker/src/lib.rs`: one module line each |

## Scope

Leadership among workers, the frame in which every area registers a repeating pass, and the passes of this area: queued runs without a job, runs with a lapsed lease, work that waits too long for a person or a computer, control leases without an expiry job.

Not here: the passes of other areas (table below), dead jobs of Graphile (TS only; `rakazo_jobs` has its own, see T14-12).

## Today in Rust

- `run_failure.rs` `run_reconciliation_loop`: every 30 s `reconcile_abandoned_runs`. Every worker does it; the rows are locked, so this is correct. Move it into the frame.
- `main.rs` ticks routines every 30 s. Keep it; the claim of each routine is atomic.
- BIL-13, MSG-4, MSG-14 and BIL-17 say "the worker's sweeps". They register here when this package is in main; until then they have their own loop.

## Contract

```rust
// bins/worker/src/sweeps/mod.rs
pub struct Sweep { pub name: &'static str, pub every: Duration, pub run: SweepFn }   // SweepFn: (SweepCtx) -> Result<usize, SweepError>
pub struct SweepCtx { pub pool: PgPool, pub queue: PgJobQueue, pub stopping: AbortSignal, pub lease: HeldLease }
pub fn register_sweeps(list: &mut Vec<Sweep>, deps: &SweepDeps);   // one line per area between // areas:start and // areas:end
```

## Behaviour

`R` = `packages/adapters/src/runs/wakeups/job-reconciler.ts`, `S` = `packages/adapters/src/runs/lifecycle/stuck-work.ts`, `C` = `packages/core/src/runs/stuck-work.ts`, `D` = `packages/db/src/runs/expire-stuck-run.ts`.

| Id | Rule | TS |
|---|---|---|
| T14-1 | One worker leads: lease `worker-sweeps`, ttl 60 s, taken from MTG-1. Others try again every 30 s. A lost lease stops the passes at once; a pass already writing finishes its transaction. | R:38-110 |
| T14-2 | While TS workers may run on the same database, the leader also holds the session advisory lock with the keys at the cited lines on its own connection, so that only one of both servers sweeps. Without the lock no sweep runs. | R:30-33 |
| T14-3 | Tick 30 s. Passes run one after another, each with its own `every`. A pass that fails is logged by name and class and does not stop the others. | R:19-29, 165-195 |
| T14-4 | Database down: the wait doubles from 30 s to at most 2 min; one log line at the start and one at the end. | R:19-29 |
| T14-5 | A pass reads at most 100 rows at a time, in the order `createdAt, id`, with a cursor, and checks `stopping` between pages. | R:411-528 |
| T14-6 | **Queued runs:** a run `queued` and due, or `leased`/`running` with a lapsed lease, without a live `rakazo_jobs` row → its job is written with the key `run:<id>`, due now. The run is not changed. `reconcile_abandoned_runs` stays for rows that T5 gives up. | R:385-403 |
| T14-7 | **Waiting runs:** `waiting_input` or `waiting_takeover` with `wakeAt` in the past → job as in T14-6. | `run-wakeup.ts:448-452` |
| T14-8 | **Stuck work, notice.** A run that waits for a person longer than 4 hours gets one notice with the text for its kind; once per run. The time comes from `STUCK_WORK_NOTIFY_AFTER_MS`, allowed 1 minute to 30 days, otherwise the default. | C:1-147; S:1-487 |
| T14-9 | **Stuck work, end.** After 24 h (`STUCK_WORK_EXPIRE_AFTER_MS`, same limits) the run ends: its open card is closed, the run fails with the text for its kind, a routine is told, in the order of the cited transaction. | D:40-157; C:89-139 |
| T14-10 | **Takeover:** a request to take the screen that nobody took ends after 30 minutes, or at once when chat work of the same computer waits for it. Not when a person has the screen. | D:164-235; `run-wakeup.ts:469-487` |
| T14-11 | **Holding a computer:** a run whose execution lease is older than 2 × the lease time without renewal no longer blocks the queue of its computer. | `packages/adapters/src/runs/lifecycle/run-recovery.ts:1-98` |
| T14-12 | **Jobs:** rows of `rakazo_jobs` that used all attempts are deleted 7 days after their last change, once an hour. | `job-give-up.ts` (retention) |
| T14-13 | **Control leases:** an active lease whose `expiresAt` has passed and that has no `computer.control-expire` job gets one. | R:470-528 |
| T14-14 | Notices go through TOOL-8's notification function after the commit. | S |

## Passes of other areas

| TS pass | Home |
|---|---|
| call requests | MTG-14 · purchases BIL-17 · model credits BIL-13 · media videos PAG-17 · chat delivery MSG-4, MSG-14 · security events and audit log ACC-2 · native calendar MTG-10 |
| cloud agents | TOOL-24 · computer updates TOOL-30 · idle computers, computer runs TOOL-29 · home storage TOOL-31 · helper outcomes TOOL-23 · outcomes of bot messages TOOL-22 · routine items TOOL-25 |
| routine retry notices, ended routines | memory area, MEM-32. The pass over dead jobs leaves jobs `routine.retry` alone |
| strategic initiatives, chat history retention | memory area, MEM-29 |

## Transactions and order

Every row is handled in its own transaction: space share → thread → copy → run, as in T5. Re-check the condition under the lock: between the page read and the lock a person may have answered.

## Build steps

1. `stuck_work.rs`: pure limits, kinds and texts. 2. `leader.rs`. 3. Frame and the move of the abandoned-run sweep. 4. `queued_runs.rs`. 5. `stuck_runs.rs`, `stuck.rs`. 6. `control.rs`. 7. Wiring and stop: the leader releases its lease before the pool closes.

## Acceptance tests — `bins/worker/tests/pg_sweeps.rs`

1. Two workers: one leads; it stops; the other leads after the ttl. 2. The advisory lock is held by another session: no pass runs. 3. A queued run without a job gets exactly one; a run with a live job none. 4. A card of 4 h and 1 minute: one notice, not again on the next tick. 5. 24 h: run failed, card closed, text exact, routine informed. 6. An answer arrives between page read and lock: nothing is ended. 7. Takeover of 31 minutes: ended; with a person on the screen: kept. 8. Chat work waits behind a takeover request of 1 minute: ended, the waiting run starts. 9. One pass returns an error: the next pass runs. 10. 250 due rows: three pages, all handled. 11. Stop during a page: ends after the current row. 12. Limits from the environment: 30 s, 31 days, text → default.

## Traps

- Set times by SQL in the past; do not sleep.
- A session advisory lock lives on one connection. Keep that connection out of the pool's recycling; when it closes, leadership is gone.

## Open points

- The four passes without a home belong to routines and retention. Decide who takes them before the TS worker is switched off.
