# TOOL-13 · The worker runs several jobs at once, admits runs by memory, and stops cleanly

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (claim and settlement of runs). Before ORG-14 or after it, not at the same time: both edit `dispatch.rs`. |
| Grade | B. Deep review after the run. |
| Size | about 1,000 new lines |
| Files you may create or edit | new: `bins/worker/src/jobs/mod.rs`, `bins/worker/src/jobs/{hold,lanes}.rs`, `bins/worker/src/admission.rs`, `bins/worker/src/queue_health.rs`, `bins/worker/tests/pg_worker_lanes.rs`; edit: `bins/worker/src/{dispatch,main,drain,config,queue}.rs`, `crates/db/src/queue.rs` (claim by lane; only add) |
| Shared lines | `bins/worker/src/lib.rs`: `pub mod jobs; pub mod admission; pub mod queue_health;` |

## Scope

Job lanes, one registration form for every background job with its owner and pause rule, memory admission for runs, health of the queue, shutdown.

Not here: the jobs themselves, waiting for a busy chat (ORG-14), sweeps (TOOL-14).

## Today in Rust

- `dispatch.rs` `run_dispatch_loop` claims one job, awaits its handler, then claims the next. One long run blocks every other job of the process.
- `HandlerOutcome`, `JobContext`, `HandlerRegistry` are right; keep them. `lease::Heartbeat` renews the job lease for runs only; every other handler must end within `LEASE_SECS` (300).
- `drain.rs` `RunDrain` follows the TS rule. `queue.rs` `claim_supported` claims by task name.

## Contract

```rust
// bins/worker/src/jobs/mod.rs
pub struct JobSpec { pub name: &'static str, pub lane: Lane, pub owner: OwnerOf, pub held_while_paused: bool,
    pub handler: JobHandler }
pub enum Lane { Run, Background }
/// Who the job acts for. The frame loads it, checks it, and gives it to the handler.
pub enum OwnerOf { System, Lookup(OwnerFn) }            // OwnerFn: (pool, payload) -> Option<JobOwner>
pub struct JobOwner { pub space_id: String, pub user_id: String }
pub fn register(registry: &mut HandlerRegistry, spec: JobSpec);
```

Jobs of other plans that already call `registry.register(name, handler)` keep working: they count as `Background`, `System`, not held.

## Behaviour

`W` = `packages/adapters/src/runs/wakeups/run-wakeup.ts`, `J` = `packages/adapters/src/runs/wakeups/background-job-handlers.ts`, `E` = `packages/adapters/src/runs/lifecycle/run-execution.ts`.

| Id | Rule | TS |
|---|---|---|
| T13-1 | Each claimed job runs in its own task. Jobs other than runs: at most `GRAPHILE_WORKER_CONCURRENCY` at once (default 4). Runs: no fixed number, admission decides (T13-4). Background jobs never wait behind runs, nor runs behind them. | `apps/worker/src/index.ts:280`; W:60-173 |
| T13-2 | Two claim loops, one for `run.continue`, one for the other names. Each claims only when it has room. The poll interval stays; a wake through the existing notification is used when there is one. | W:233-328 |
| T13-3 | Among due runs, those of triggers `routine` and `reaction` form a lane of their own: each scan claims from both, so many routines do not delay a person. Order inside a lane: due time, then id. | W:425-465 |
| T13-4 | Admission: a run starts when nothing runs, or when the free memory is above the reserve. Reserve = 4 × the attachment limit. Free memory = available memory of the host, or inside a cgroup limit − usage + `inactive_file`. Not readable → admit. | E:37-118 |
| T13-5 | A run that is not admitted is not claimed: its job stays due, and the loop looks again after the poll interval. Logged once when waiting starts (`run.admission_wait`) and once when it ends (`run.admission_resumed`), with counts and no ids of people. | E:77-118 |
| T13-6 | One run id runs at most once in a process. A second wake during the run is remembered and the job is due again when the first one ends. The database claim stays the real guard. | W:130-172 |
| T13-7 | Frame for `Lookup` jobs: no owner found → the row is gone, acknowledge. Owner found → the handler gets it and uses `Tenant`. | J:81-95, 206-590 |
| T13-8 | Paused space and `held_while_paused`: the job is put back for 10 minutes without counting an attempt. A failed look at the pause state counts as a failed attempt, not as "not paused". | J:99, 170-197 |
| T13-9 | Values for the jobs of this plan: `computer.machine-cleanup` system, not held · `computer.update` held · `computer.sleep` not held · `computer.control-expire` not held, try again after 30 s or the provider's time · `approval.expire` not held · `cloud_agent.poll` held. Others: their own plan; read the cited lines for the name you register. | J:308-324, 378-422, 450-461 |
| T13-10 | Every job's lease is renewed while its handler works, with the interval that runs use. A lost lease cancels the handler's signal; the outcome of such a handler is not written. | `bins/worker/src/dispatch.rs:96-98`, `dispatch/lease.rs` |
| T13-11 | A panic in a handler counts as a failed attempt; the loop goes on. | `apps/worker/src/index.ts:349-366` |
| T13-12 | Job failures: attempts and delay as today. The last attempt is logged as an error with name, id and class. | `packages/adapters/src/runs/lifecycle/job-give-up.ts` |
| T13-13 | Stop: (1) no new claim; (2) runs go on until they end or the drain limit fires, then yield at the next step and go back to the queue; (3) background jobs get their signal and at most 45 minutes, like TS; (4) tool handlers that are running are waited for, never dropped; (5) health file removed, pool closed last. A second signal ends the drain at once. | W:28-58; `wakeups/wakeup.ts:288-306`; `apps/worker/src/index.ts:308-336` |
| T13-14 | During the drain, leases of runs and jobs are renewed until each ends. | W:36-41 |
| T13-15 | Queue health every 30 s: queued runs whose trigger is neither `routine` nor `reaction`, unchanged and due for more than 30 s, without the bot's own computer being busy with another run → one error line `run.queue_delayed` with count, oldest wait, oldest run id, running runs, pool numbers. One info line `run.queue_recovered` when it is over. | W:338-400 |
| T13-16 | The pool has at least 6 connections; below that the worker warns and uses 6. | `apps/worker/src/index.ts` (pool minimum) |

## Transactions and order

None new. The claim by lane is one statement with `FOR UPDATE SKIP LOCKED`, like the present claim, with the condition on the run's trigger by a join on `public.rakazo_runs`/`runs` for the run lane.

## Build steps

1. `jobs/mod.rs`, `hold.rs`. 2. `admission.rs`: pure `decide(active, free, reserve)`, and reading `/proc/meminfo` and cgroup v2 files behind a trait. 3. `lanes.rs`: the two loops with a `JoinSet`. 4. `dispatch.rs`: `run_dispatch_loop` becomes a thin call; move code out, the file must get smaller. 5. Stop order in `main.rs`. 6. `queue_health.rs`.

## Acceptance tests — `bins/worker/tests/pg_worker_lanes.rs`

1. A run that waits on a gate; ten background jobs finish meanwhile. 2. Six background jobs with concurrency 4: never more than 4 at once. 3. 50 due routine runs and one person's run created last: the person's run starts in the first scan. 4. Admission: free memory below the reserve with one active run → the second is not claimed, its attempt count is unchanged; after the first ends it starts. 5. The same with nothing active: starts. 6. The same run woken twice during its turn: exactly one more delivery afterwards. 7. Paused space: job put back, attempts unchanged, due in 10 minutes; resumed space: runs. 8. A handler longer than the lease time (use a short lease in the test): no second worker takes the job. 9. Panic: attempt counted, next job runs. 10. Shutdown during a tool handler: the handler finishes, its result is stored, the run is queued again, no attempt lost. 11. Second signal: the run yields at the next step. 12. Two workers, 200 jobs: each runs once. 13. Queue health: one error line, then one recovery line.

## Traps

- `select!` on a handler future would drop it when another arm wins. Spawn it and keep the handle.
- Small pools: a handler that holds a transaction and asks the pool for a second connection blocks the process. Test 12 uses a pool of 6.
- Memory mode has one queue without lanes; keep its order for the existing tests.

## Open points

- TS runs a fixed start hand-off between processes (`runs:ready`). Here the queue row is the hand-off; no second channel is needed.
