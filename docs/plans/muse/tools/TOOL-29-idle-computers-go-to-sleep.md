# TOOL-29 · A computer that nobody uses is saved and goes to sleep

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-13 (jobs), TOOL-14 (sweeps), TOOL-15, TOOL-20, TOOL-27, TOOL-32 (end of control), TOOL-17 (markers of background work), BIL-14 (allowance) |
| Grade | B |
| Size | 1 job, 2 sweeps, 3 procedures · about 1,400 new lines without tests |
| Files you may create or edit | new: `crates/computers/src/{sleep,sleep_claim,sleep_holds,activity_scripts,disk,notes}.rs`, `crates/db/src/computer_runs.rs`, `bins/worker/src/computer_sleep.rs`, `bins/worker/src/sweeps/computers.rs`, `bins/api/src/rpc_computer_awake_pg.rs`, `bins/worker/tests/pg_computer_sleep.rs` |
| Shared lines | one line each in the areas blocks of `bins/worker/src/jobs.rs` and `bins/worker/src/sweeps/mod.rs`; module lines in `crates/computers/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`; allow list: `computer/heartbeat`, `computer/dismissDiskWarning`, `computer/commands` |

## Scope

Job `computer.sleep`; the sweep for computers without a job; the sweep that repairs the records of running time; `computer.heartbeat`; `computer.dismissDiskWarning`; `computer.commands`; measuring the disk; the two notes in the chat (cannot be saved, cannot be stopped); ending the work of cancelled group runs on their computers.

## Today in Rust

T2 writes `computer_runs` (`bins/api/src/rpc_computer2/pg_usage.rs`) and answers the two procedures in an earlier form (`pg_access.rs`). No computer ever sleeps. Move the functions of `pg_usage.rs` into `crates/db/src/computer_runs.rs` and let T2's file call them.

## Contract

```rust
pub async fn schedule_sleep(queue, computer_id: &str, not_after: Option<Ts>, not_before: Option<Ts>);   // never fails its caller
pub async fn sleep_if_idle(deps: &ComputerDeps, computer_id: &str) -> Result<SleepOutcome, SleepError>;
pub async fn cancel_run_work(deps, computer: &ComputerRef, computer_id: &str, run_id: &str, cx);
pub async fn stop_group_work(deps, actor, cancelled: &CancelledGroupWork);                               // for ORG-10, ORG-34
pub async fn measure_disk(provider, computer, cx) -> Option<Disk>;   pub fn disk_percent(used, free) -> Option<u8>;
pub async fn post_computer_note(deps, computer, nonce: &str, text: &str);
```

Job key: the one of `computerSleepJob` in `packages/adapter-kit` (one per computer, a new one replaces the old one, except from the sweep, which keeps an existing one).

## Tables

`computers`, `computer_runs`, `computer_execution_leases`, `runs`, `bots`, `threads`, `messages`, `events`.

## Behaviour

`I` = `packages/adapters/src/computers/computer-idle.ts`, `D` = `computer-disk.ts`, `N` = `computer-notes.ts` beside it, `AC` = `packages/adapters/src/cloud-agents/coding-agent-activity.ts`, `R` = `packages/db/src/computers/computer-runs.ts`, `C` = `apps/api/src/routes/computer.ts`.

### Times

| Id | Rule | TS |
|---|---|---|
| T29-1 | `SANDBOX_IDLE_MS` 10 min, at least 30 s; the value `0` switches sleep off everywhere. `ROUTINE_SANDBOX_IDLE_MS` 60 s, never longer than the first. `COMPUTER_MAX_ACTIVE_MS` 2 h for a provider that bills while running, `0` = none, else at least 60 s. `COMPUTER_MAX_ACTIVE_UNBILLED_MS` none. `COMPUTER_BACKGROUND_WORK_MAX_ACTIVE_MS` 30 min, never longer than the maximum. A value that is not valid gives the default. | I:359-406 |
| T29-2 | The job is due at now + idle time, or earlier (`not_after`), but not before `not_before`. A provider that limited requests gives `not_before`. | I:408-431 |

### One look at a computer

| Id | Rule | TS |
|---|---|---|
| T29-10 | Nothing to do: no machine; state neither `running` nor `suspending` for more than 60 min; a kind that runs on the person's own machine. | I:491-495, 981-987 |
| T29-11 | Control that has ended is ended first (TOOL-32). The provider confirms "running" within the cited time → `lastSeenAt` of the open record. | I:497-523; R:88-104 |
| T29-12 | **What keeps it awake**, in this order: (a) a run with a live execution lease, an executing state and a live run lease, or a run that waits for a person while the person has control; (b) a request to take over that is less than 30 min old, only with a provider that does not bill while running; (c) background work of a shell; (d) a coding program that wrote to its session file within the idle time. | I:530-586, 1092-1114, 1148-1167; AC:3-73 |
| T29-13 | The allowance of the organization is used up: nothing keeps it awake. Maximum time reached: (a) counts only for executing runs, (c) does not count. Person in control: the limit for background work does not apply. | I:532-552 |
| T29-14 | Awake: next look is scheduled (with the end of the limit, if sooner) and the provider gets `keep_alive`; "gone" and outages there are ignored. | I:575-586, 972-978 |
| T29-15 | Stopped by the provider already, saved since the last use, no mounted disk token: only the row changes to `suspended`; the record ends as `gone`. | I:824-920 |
| T29-16 | **Claim**: conditional change to `suspending` with a new stamp in `updatedAt`; condition: same state, machine and stamp, no maintenance, no live execution lease except of runs that wait for a person. Refused: later. | I:588-610, 1129-1145 |
| T29-17 | Save with TOOL-27. The claim changed during the save: back to `running`, later. | I:630-658 |
| T29-18 | Save failed. **Gone**: row of a lost machine, record `gone`. **Damaged or disk too large**: stop without saving. **Too large, not written, not reachable**, and the provider keeps the disk: stop without saving. Everything else: back to `running`, later; too large → note T29-30. | I:659-716, 942-965 |
| T29-19 | After the save all of T29-12 is read again. Something is there: back to `running`. The stamp is another one: back to `running`. | I:718-756 |
| T29-20 | Stop. Failed and the maximum time is reached and the error says the machine cannot be reached: once more without saving. Still failed: back to `running`, note T29-31. | I:758-783 |
| T29-21 | Success: `suspended`, `runningSince` empty, control released, disk reading; only if the claim is still ours. Record ends as `idle`, `active_limit` or `allowance`; a recording of teaching ends; event `computer.status` in every chat of its bots. With `allowance` the cited note, once for each stretch. | I:784-816; `packages/adapters/src/computers/computer-status-events.ts:3-22` |
| T29-22 | "Our claim": id, state, machine and exactly our stamp; within half the time of an execution lease also a later stamp. | I:605-623 |

### Scripts, notes, disk, records

| Id | Rule | TS |
|---|---|---|
| T29-30 | Note "cannot be saved": text and nonce as cited, once for each stretch and saved revision. | I:922-936 |
| T29-31 | Note "cannot be stopped": text as cited, error line `computer.stuck`. Notes are system messages of kind `meta`, one transaction for each chat. | N:14-77 |
| T29-32 | The scripts that find, sweep and end background work are copied as text from I:89-247 and I:332-357. The probe ends with 0 = work, 1 with the idle word = none, everything else = unknown, and unknown keeps the computer awake (I:1169-1220). | I:89-260, 332-357, 1169-1220 |
| T29-33 | `stop_group_work`: for each cancelled run with a machine: end its work, release its screen; then the leases of these runs are freed. | I:280-330 |
| T29-34 | Disk: `df -Pk .`, 5 s; percent rounded up; note for the bot from 85, warning for the person from 90; below 90 a hidden warning is forgotten. Never waits for it, never fails a run. | D:8-94 |
| T29-35 | Sweep every 10 min: every computer with a machine (not the person's own) that is `running` or left in `suspending` for 60 min gets a job if it has none. | I:1034-1065 |
| T29-36 | Sweep of records with the two statements of R:153-186. | R:147-186 |

### Procedures

| Id | Rule | TS |
|---|---|---|
| T29-40 | `heartbeat`: a given `controlLeaseId` that is not the person's live one: 409 `Computer control ended.` The holder's lease gets 90 s more. A running computer: new `updatedAt`, `keep_alive`, next look; past its maximum the look is now. | C:847-885; `apps/api/src/computers/computer-control.ts:182-203, 279-296` |
| T29-41 | `dismissDiskWarning`: the percent of now is stored. No computer: `{ok: true}`. | C:389-399 |
| T29-42 | `commands`: the newest `COMPUTER_COMMAND_HISTORY_EVENTS` events `computer.command` of space and bot (time, then id, newest first), turned round, then folded with `foldComputerCommands` (open it: start, progress and end of one command become one entry). Private bot: only events of the caller's own chat. An event that does not fit the schema is left out. | C:667-689 |

## Access

The job and the sweeps work as the system. The procedures use T2's lookup.

## Transactions and order

Read → claim → save → read again → stop → row → record. No transaction is open during a call to the machine. Each step back is conditional on the own claim.

## Build steps

1. Times and limits as pure functions. 2. `computer_runs.rs`. 3. Holds. 4. Claim and loop with the fake provider. 5. Scripts in a container of the computer image, if Docker is there; else say so. 6. Sweeps. 7. Procedures.

## Acceptance tests

Port the cases of `packages/adapters/src/computers/computer-idle.test.ts` and, if present, `computer-idle.postgres.test.ts`. Named: 1. every hold of T29-12 before and after the save; 2. run starts during the save: computer stays up, run works; 3. two jobs for one computer; 4. save too large, with and without a provider that keeps the disk; 5. machine gone during save and during stop; 6. rate limit with waiting time; 7. allowance used while a run works; 8. old claim of 61 minutes; 9. probe answers nonsense; 10. heartbeat with another person's lease.

## Traps

- `updatedAt` is the claim. Never change it in a statement that is not the owner of the claim, except where the table says so.
- T2's old claim prefix: TOOL-27 T27-15.

## Open points

None.
