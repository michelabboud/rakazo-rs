# TOOL-15 · Starting a computer: one owner of a start, restore, recovery

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-20 (crate `crates/computers`, errors, fake), TOOL-40 (`HomeStore`), T2 (`pg_usage.rs`), BIL-14 (`plan_computer_start`, `allowance_used_up`; until it is in main call a trait `StartLimits` whose default allows everything at size `standard`), ORG-1 (`change_signals`) |
| Grade | B, with the concurrency cases 1–9 written by Ari or Opus before the run |
| Size | no procedure · about 1,400 new lines |
| Files you may create or edit | new: `crates/computers/src/{start,claims,wait,layout,locale}.rs`, `crates/db/src/computer_rows.rs`, `crates/db/src/computer_runs.rs`, `crates/computers/tests/pg_computer_start.rs` |
| Shared lines | `crates/computers/src/lib.rs`: the five `pub mod` lines · `crates/db/src/lib.rs`: `pub mod computer_rows;` `pub mod computer_runs;` |

## Scope

The one function that brings a stored computer to `running`: who may start it, what happens when two callers try, restoring the saved workspace on a new machine, the single automatic recovery of a damaged one, what is stored when a start fails, and the record of running time.

Not here: replacing or stopping a computer and the API's use of this (TOOL-27); leases of runs (TOOL-43); how a home is stored (TOOL-40, 41, 42).

## Today in Rust

- T2's `bins/api/src/rpc_computer2/pg_lifecycle.rs` has a claim for the API's boot, stop and reset with `maintenanceId`; it neither restores nor saves a home and no worker can use it. Take its `pg_usage.rs` as the base of `computer_runs.rs` and let `pg_usage.rs` call the new module only if that needs no other change; otherwise TOOL-27 does it.
- The worker uses no provider at all.

## Contract

```rust
pub struct ComputerDeps { pub pool: PgPool, pub sandbox: Arc<dyn SandboxProvider>, pub home: Arc<dyn HomeStore>,
                          pub limits: Arc<dyn StartLimits>, pub data_dir: PathBuf }
pub struct StartContext { pub operation_id: String, pub run: Option<RunLeaseRef>, pub bot_id: Option<String>,
                          pub lease: Option<ExecutionLease>, pub signal: AbortSignal }
pub async fn provision(deps: &ComputerDeps, computer_id: &str, cx: &StartContext, holder: ControlHolder,
                       progress: Option<&dyn Progress>) -> Result<ComputerRef, StartError>;
pub enum StartError { Busy(&'static str), RecoveryRequired, AllowanceUsed, Cancelled, Sandbox(SandboxError), Storage(sqlx::Error) }
```

`Busy` carries a reason word for the log only; people read `Computer is busy`.

## Tables

`computers`: `state`, `kind`, `providerRef`, `homeKey`, `homeRevision`, `homeRevisionAt`, `scope`, `userId`, `spaceId`, `maintenanceId`, `restorePending`, `screenGeneration`, control columns, `runningSince`, `runningSize`, `runningSizeSince`, `ownConnection`, `autoRecoveredAt`, `updatedAt`. `computer_execution_leases`, `computer_runs`, `runs` (leases), `user` (`timezone`, `locale`), `bots`. The column list is `prisma/schema.prisma:2485-2640`; check names before the first query.

## Behaviour

`L` = `packages/adapters/src/computers/computer-lifecycle.ts`.

| Id | Rule | TS |
|---|---|---|
| T15-1 | A claim is the row in `booting` or `suspending` with the claimer's own `updatedAt`. That stamp is the token of every later write of the same start: each `UPDATE` names `state`, `updatedAt`, the reference and kind read before, and `maintenanceId`, and must hit one row. | L:443-473, 667-703 |
| T15-2 | A claim is abandoned only when its stamp was already at least 5 minutes old when this caller read it first. Younger, or no stamp → busy. | L:81-100, 363-387 |
| T15-3 | The new stamp is the larger of now and the old stamp plus 1 ms, so a repeated claim always changes it. | L:455-461 |
| T15-4 | Checks before anything starts, in this order: a live `suspending` is waited for, and if it does not settle → busy `not_ready`; `quarantined` → `RecoveryRequired`; another operation's `maintenanceId` → busy `maintenance`; a control lease that has run out is released first (TOOL-32 `expire_control`), and if it is still there → error. | L:274-292 |
| T15-5 | `running` with a reference, no `restorePending`, and the provider confirms it → no new claim. The row is stamped (`updatedAt`, `runningSince` if it was empty) under a condition on state, reference, kind, `screenGeneration`, `maintenanceId` and the bot it serves; then `prepare`, then the folder layout. If setup says `Damaged`, go on with the claim below; any other error goes out. | L:296-349 |
| T15-6 | The confirmation is asked up to three times, after 250 ms and 750 ms, only for errors that may be tried again. No confirmation → go on as if it were not running. | L:827-848 |
| T15-7 | Then the allowance, with the kind the provider would start now and whether the member's own provider account pays. Used up → `AllowanceUsed`; the row is untouched. | L:351-361 |
| T15-8 | `booting` found: another run with a live lease on this computer → busy, also when the stamp is old. A shared computer whose caller holds an execution lease skips this check and the wait; the lease condition of the claim decides. Otherwise wait for the other start (T15-9). | L:375-397, 421-430 |
| T15-9 | Waiting for a start: up to 40 looks, 250 ms apart. After the wait: `booting` that this caller never stamped → busy; `running` while this caller came to reclaim → busy. | L:82-83, 398-419, 868-883 |
| T15-10 | Claiming an abandoned `booting` or `suspending` also needs: no live execution lease except the caller's own (run and fence). The other end-of-start writes do not have this condition. | L:106-133, 443-450 |
| T15-11 | With a bot in the context the claim and the final write need that the computer still serves this bot: `computerServesBot` in `packages/db/src/computers/computers.ts:189-203`. | L:469, 675 |
| T15-12 | Before the provider call the home store brings its copy on the server up to date, only for a kind that mounts the server's home. The copy of a computer that is being reconnected is kept. | L:485-507 |
| T15-13 | Start request: home key, home path, old reference and kind, `saved_at` = time of the last save (none when the home is `empty`), size and trial, and the owner's time zone and language. If the owner cannot be read, the start goes on without them. | L:205-227, 509-531 |
| T15-14 | `SizeUnavailable` → once more without size and trial, logged. | L:532-544 |
| T15-15 | The machine is a replacement when the start reclaimed an abandoned boot, `restorePending` was set, the machine is `fresh`, or reference or kind differ. A fresh machine under the old name, and any machine of a reclaimed boot, is marked `restorePending = true` at once, before setup. | L:474-484, 545-568 |
| T15-16 | Setup: `prepare` → restore the home if it is a replacement → folder layout (T15-21). Progress words: `recreating`, `restoring`, `reconnecting`. | L:569-595 |
| T15-17 | If the start was allowed only because of the member's own account and the machine does not use it, the allowance is checked again; used up → the start fails and the machine goes. | L:598-608 |
| T15-18 | Setup says `Damaged`: one automatic recovery, taken by a conditional write (`autoRecoveredAt` is empty or older than the last save). Fresh machine → destroy; else stop with `discard_unsaved`; then start, mark and set up again. Not available, or damaged again → the recovery is spent. | L:610-643, 850-866 |
| T15-19 | Success: one transaction writes `running`, reference, kind, own connection, `restorePending = false`, `runningSince`, the size of the stretch, and (unless it was a reconnect) the control holder, and deletes the job that would remove this machine (key of `machine-cleanup`, TOOL-31). A reconnect to a machine that never stopped keeps `runningSince` and the size. | L:654-706 |
| T15-20 | After the commit: announce `running` for a run that started it; end a recording whose control lease had lapsed; open the running-time row; on a shared computer that was started, remove folders of deleted bots (its failure is logged only). The running-time row that was open ends as `gone` when the stored state was `running`, else `reconciled`. | L:644-653, 707-732; `packages/db/src/computers/computer-runs.ts:1-186` |
| T15-21 | Layout of a shared computer: `shared` and `bots/<bot id>`; a computer of one bot has none of this. | `packages/adapters/src/computers/computer-workspace.ts:173-187, 203-271` |
| T15-22 | Failure: a machine made by this start is rolled back, except on a reconnect to an existing one. Fresh → destroy; busy → stop, else destroy; other → stop. If the caller's signal has ended, the roll back gets its own 30 s. | L:739-747, 909-947 |
| T15-23 | State after a failure: `quarantined` when damage outlived the recovery or a stop was not confirmed; `running` when it was a plain reconnect; else `error`. A machine that could not be rolled back stays stored with `restorePending`. A damaged one also sets `restorePending`, and control is released when the stop was confirmed. | L:748-803 |
| T15-24 | If recording the failure fails too, both errors go out together. If only the roll back failed because the provider was not reachable, the first error goes out. | L:793-819 |
| T15-25 | Log lines `computer.provisioned` (provider, operation create, resume or reuse, three durations) and `computer.busy` (reason, observed state). No reference, no address. | L:254-274 |

## Access

The caller has proved that the person or run may use the computer. This module proves only T15-11.

## Transactions and order

No provider call and no home store call inside a transaction. Each write above is its own short transaction. Two writes of one start may be minutes apart; the stamp protects them. If the process dies, nothing is repaired here: the next start reclaims after five minutes.

## Build steps

1. `computer_rows.rs`: read, claim, mark, activate, fail, each one function with its full condition, returning `bool`. 2. `computer_runs.rs`. 3. `wait.rs`, `layout.rs`, `locale.rs`. 4. `start.rs`: one function per phase, under 150 lines each. 5. Tests.

## Acceptance tests — `crates/computers/tests/pg_computer_start.rs` with the fake provider

1. Two starts at once on a stopped computer: one provider call, one `Busy`. 2. Abandoned boot: two reclaim at once, one wins. 3. A young boot of another caller: busy, no wait. 4. An old boot whose run still has its lease: busy. 5. Shared computer, two bots, the second one's lease appears during the start: the first one finishes. 6. The row changes during the provider call: `activation_lost`, the machine is rolled back, the row is the winner's. 7. Process death after T15-15: the next start restores. 8. Stop waits: a suspending computer that settles in time, one that does not. 9. A maintenance claim of another operation. 10. Reuse of a running machine: no claim, same `runningSince`, same `screenGeneration`. 11. Fresh machine: home restored before the bot's folder is made. 12. Damaged once: recovered, `autoRecoveredAt` set. 13. Damaged twice: `quarantined`, `restorePending`, control released. 14. Damaged again after a newer save: recovery allowed again. 15. Size not available. 16. Allowance used: no provider call, row unchanged. 17. Unconfirmed stop in the roll back: `quarantined`, reference kept. 18. Running-time rows: start, reconnect, loss at the provider. 19. Cancel in each phase: no row stays in `booting`.
TypeScript cases to carry over: `packages/adapters/src/computers/computer-lifecycle*.test.ts`.

## Traps

- Do not re-read the row to learn your own stamp. Keep the value you wrote.
- `updatedAt` has milliseconds in the database. Cut the Rust time to milliseconds before you write and compare.
- A run's lease alone does not protect a shared computer; its execution lease does.

## Open points

- T2's lifecycle must not run beside this one for longer than one release. TOOL-27 follows directly.
