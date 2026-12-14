# TOOL-27 · Stopping, resetting and replacing a computer without losing its files

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-15, TOOL-40, T2 (merged) |
| Grade | B; cases 1–8 by Ari or Opus before the run |
| Size | 3 procedures moved onto the library (`computer/boot`, `computer/stop`, `computer/reset`) · about 1,200 new lines |
| Files you may create or edit | new: `crates/computers/src/{save,stop,replace}.rs`, `crates/computers/tests/pg_computer_replace.rs`; edit: `bins/api/src/rpc_computer2/pg_lifecycle.rs` (it keeps access checks and answers, and calls the library), `bins/api/src/rpc_computer2/pg_usage.rs` (calls `rakazo_db::computer_runs`), `bins/api/src/lib.rs` or the state file that builds `PgComputerStore` (one field `ComputerDeps`) |
| Shared lines | `crates/computers/src/lib.rs`: `pub mod save; pub mod stop; pub mod replace;` |

## Scope

Saving the files of a computer into its stored home, stopping it, and `replace(mode)` for the three modes `recover`, `reset`, `update`. The API's boot, stop and reset use the same code as the worker from now on.

Not here: the procedures `recover` and `update` (TOOL-30); the idle loop (TOOL-29); saving at the end of a run (TOOL-43, which calls `save::checkpoint`).

## Today in Rust

T2's stop and reset work on the machine alone. A reset makes an empty computer, because nothing restores the home and nothing saved it before. That is what this package changes.

## Contract

```rust
pub async fn checkpoint(deps, computer: &ComputerRow, cx: &StartContext) -> Result<Option<SavedHome>, SaveError>;
pub async fn checkpoint_and_stop(deps, claim: &SuspendClaim, cx) -> Result<StopOutcome, StopError>;
pub enum ReplaceMode { Recover, Reset, Update { update_id: String } }
pub async fn replace(deps, computer_id: &str, mode: ReplaceMode, cx, progress) -> Result<ComputerRef, ReplaceError>;
```

## Tables

As TOOL-15, and `computer_home_versions` (only through `HomeStore`), `runs`, `spaces` (deletion lock).

## Behaviour

`L` = `packages/adapters/src/computers/computer-lifecycle.ts`, `W` = `packages/adapters/src/computers/computer-workspace.ts`.

| Id | Rule | TS |
|---|---|---|
| T27-1 | Nothing is saved from a computer with `restorePending` or in `booting`: the answer is `None` and the stored home stays. The same when `screenGeneration` changed while the files were read. | W:423-500 |
| T27-2 | A save streams the export into a staging folder of the home store, then commits it as a new revision. Bytes wait in memory for at most 8 MiB. Folders and files that the save policy excludes are skipped (TOOL-40). | W:38-121, 401-421 |
| T27-3 | Free space on the server: 2 GiB must stay free. Checked before the first file and again after every 256 MiB; 4,096 bytes are counted for each file. Too little → `WorkspaceSaveFailed { disk_error: true }`. | W:123-128 |
| T27-4 | If the machine mounts the server's home, no file is copied: the save only writes a new revision of what is there. | W:130-152 |
| T27-5 | After a save `homeRevision` and `homeRevisionAt` are written without changing a running claim: `updatedAt` keeps its value. | W:623-644; `packages/adapters/src/storage/home-object-store.ts:670-703` |
| T27-6 | Stop: claim `running → suspending` with a new stamp, then save, then stop, then `stopped` or `suspended` with the values of `stoppedComputer`. If the save fails the machine keeps running and the row goes back to `running`. If the stop is not confirmed (`UnsafeStop`) → `quarantined`. | W:646-668; `packages/core/src/computers/computer-state.ts:1-47` |
| T27-7 | `replace`: modes `reset` and `update` refuse while a person holds the screen; a takeover that this operation's own person left idle is handed back first. A live `suspending` is accepted only by `reset`. | L:1382-1500 |
| T27-8 | While the computer's space is being deleted, no replacement starts: `ComputerSpaceDeletingError`, shown as busy. | L:200-201, 1382-1500 |
| T27-9 | The claim is `suspending`. After the claim, runs that use the computer are read again. A `reset` or `update` that finds one gives the claim back and answers busy. Which runs count: `computerReplacementRuns`. | L:153-155; `packages/core/src/runs/run-state.ts:185-193` |
| T27-10 | Control is revoked, a recording ends, and the event `computer.takeover.released` with holder `none` is written. | L:1500-1560 |
| T27-11 | Before the machine goes its files are saved: for `update` always; for `recover` when the machine is running. A `recover` may go on without a save when the save fails before the export was complete, with the log line `computer.checkpoint_skipped`. An `update` may not. A `reset` does not save: the person asked for an empty machine from the stored home. | L:1560-1640 |
| T27-12 | Then the machine is destroyed, for `recover` with `discard_unsaved`. Already gone counts as done. Not confirmed → `quarantined` and an error. | L:1640-1690 |
| T27-13 | The row gets the values of a stopped computer; `autoRecoveredAt` and the disk reading are cleared; the running-time row ends as `replaced`. Then `provision` (TOOL-15). A failed start leaves the state that TOOL-15 wrote. | L:1640-1703 |
| T27-14 | Progress words, in order: `saving`, `recreating`, then those of TOOL-15. | L:77-79, 1382-1703 |
| T27-15 | API: access, texts and answers stay as T2 built them. The claim prefix `api_computer_lifecycle_` is replaced by the stamp rule of TOOL-15, plus `maintenanceId` as the operation id. Rows that an old process left with the prefix are treated as abandoned after five minutes. | — |

## Access

T2's checks. The library trusts the ids.

## Transactions and order

No provider or file work in a transaction. Order for a stop: claim → save → stop → settle. For a replacement: claim → control → save → destroy → settle → start.

## Build steps

1. `save.rs` with the fake provider and the local home store. 2. `stop.rs`. 3. `replace.rs`. 4. Move the API. T2's tests (`rpc_computer2/pg_tests.rs`) must pass unchanged except where they assert an empty home.

## Acceptance tests — `crates/computers/tests/pg_computer_replace.rs`

1. Write a file, reset: the file of the last save is there. 2. Write a file, stop, start: it is there. 3. Save fails: still running, message of `WorkspaceSaveFailed`. 4. Stop not confirmed: quarantined, nothing starts. 5. A run appears between claim and check: the claim is given back, nothing destroyed. 6. Two resets at once: one wins. 7. Person holds the screen: refused for reset and update. 8. `restorePending`: stop does not save over the stored home. 9. Recover with an export that breaks halfway: goes on; the stored home is the old one. 10. Update with the same fault: stops with an error, the machine runs. 11. Space deletion lock held: busy. 12. An excluded folder is not in the saved home.
TypeScript cases: `packages/adapters/src/computers/computer-recovery.test.ts`, `computer-workspace.test.ts`, `apps/api/src/computers/computer-stop.postgres.test.ts`.

## Traps

- Never destroy before the save has been committed or its failure was accepted by T27-11.
- A home store commit moves folders. Two saves of one home wait for each other inside the store, not in the database.

## Open points

- None.
