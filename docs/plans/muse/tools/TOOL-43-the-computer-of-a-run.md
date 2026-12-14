# TOOL-43 · The computer of a run: waiting for it, starting it late, saving, letting go

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-3, TOOL-8, TOOL-15, TOOL-27, TOOL-39; PAG-4 (`crates/core/src/attachments.rs`) and the artifact store of TOOL-47 or the local one |
| Grade | B; concurrency cases 1–8 exist before the run |
| Size | no procedure · about 1,450 new lines |
| Files you may create or edit | new: `crates/computers/src/leases.rs`, `bins/worker/src/run_computer/{mod,start,files,save,release}.rs`, `crates/db/src/computer_leases.rs`, `bins/worker/tests/pg_run_computer.rs`; edit: `bins/worker/src/run_tools/context.rs` (field `computer`), `bins/worker/src/run_turn/start.rs` (create it), `bins/worker/src/dispatch.rs` (release at the end), the place in `bins/worker/src` where the sandbox provider and home store are built from the environment |
| Shared lines | `crates/computers/src/lib.rs`: `pub mod leases;` · `crates/db/src/lib.rs`: `pub mod computer_leases;` · `bins/worker/src/lib.rs`: `pub mod run_computer;` |

## Scope

Who may use a shared computer now, starting the machine only when the first tool needs it, the copies of the chat's files on it, saving at the end, and giving the lease back. The tools are TOOL-16 to 19.

Not in it: waking the next run that waits for a bot's computer when a lease is released, or parking a run whose computer is busy at run start — ORG-32 owns both (`crates/db/src/computer_wait.rs`, adding one call in `run_computer/release.rs` after release and handling "busy" in `run_turn/start.rs`). TOOL-43 does not park runs itself.

## Today in Rust

The worker has no provider. `bins/api` builds one with `computer_providers::create_from_env`; do the same in the worker. `computer_execution_leases` is used by nothing.

## Contract

```rust
pub struct RunComputer { /* interior state */ }
impl RunComputer {
    pub async fn get(&self, reason: &str, tool: &str) -> Result<ReadyComputer, ToolError>; // starts it once; callers share one start
    pub fn started(&self) -> Option<ReadyComputer>;
    pub fn mark_dirty(&self);
    pub fn queue_files(&self, files: Vec<FileBlock>);     // files that history tools listed
    pub async fn sync_files(&self) -> Result<(), ToolError>;
    pub fn prompt_note(&self) -> Option<String>;          // TOOL-12 puts it into the turn's prompt
    pub async fn save(&self, why: SaveReason) -> Result<(), SaveError>;
    pub async fn release(&self);
}
pub struct ReadyComputer { pub reference: ComputerRef, pub row: ComputerRow, pub scope: WorkspaceScope, pub lease: Option<ExecutionLease> }
```

## Tables

`computer_execution_leases` (`computerId`, `botId`, `runId`, `fence`, `expiresAt`, …), `computers`, `runs` (`computerUseStartedAt`, lease columns), `bots.computerId`, `artifacts`. Schema: `prisma/schema.prisma:2485-2640`.

## Behaviour

`L` = `packages/adapters/src/computers/computer-lifecycle.ts`, `K` = `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts`, `T` = `packages/adapters/src/storage/thread-artifacts.ts`, `W` = `packages/adapters/src/computers/computer-workspace.ts`.

| Id | Rule | TS |
|---|---|---|
| T43-1 | Only a shared computer has execution leases. For another computer the answer is "no lease needed". | L:1119-1205 |
| T43-2 | Taking one, in one transaction: lock the bot's row, then the computer's, both `SKIP LOCKED`; a row that is locked counts as busy. Then prove that the run is `running` and the caller holds its lease. A maintenance id of somebody else → busy. | L:965-1205 |
| T43-3 | A helper run in the background gives way: when a run of a person waits for the same computer it does not take the free lease. | L:1063-1117 |
| T43-4 | One row per bot and computer. Expired, or of the same run → taken over with fence + 1. The first fence is one more than the larger of the run's fence and the last fence of this bot. A unique violation counts as busy. | L:965-1061 |
| T43-5 | Lease time 5 minutes, renewed with the run's heartbeat by run id and fence. A lost lease stops the run's work with `computer lease lost`; the run is tried again. | L:81, 1328-1345 |
| T43-6 | Waiting: the next try after 250 ms, doubled up to 5 s, or up to 30 s when a signal on the topic of the computer's leases can wake the waiter. The bot's computer changed meanwhile → `The bot's computer changed; start the task again.` The wait ends with the run's cancel or lease loss. | L:1241-1326 |
| T43-7 | Release: the row stays with an end time in the past, so the fence keeps growing. Release, expiry and takeover signal the topic. For a takeover the lease is held 24 h. | L:1347-1380 |
| T43-8 | The machine is started by the first `get`, not at the start of the run. Further calls wait for the same start. A failed start may be tried again by the next tool call. | K:250-440 |
| T43-9 | Order in `get`: lease → `provision` with holder `bot` → read the disk → plan the sleep (a routine's computer sleeps earlier, TOOL-29) → browser routing (T43-14) → files of this turn, then recent files. | K:250-440 |
| T43-10 | Files of the current message are copied before the tool runs; a missing one is an error: `Attached file is unavailable: <name>`; too large: the cited text. Path: `attachment_computer_path`, inside the bot's folder on a shared computer. Copying marks the computer dirty. | T:212-277 |
| T43-11 | Recent files: the newest attachments of the last turns of people, newest first, each once, up to the limit per message; existing copies stay; one that fails is logged and skipped; they do not mark the computer dirty. | T:279-300, 344-416 |
| T43-12 | Without a started computer the model is told the expected paths from the rows alone. | T:191-210, 370-395 |
| T43-13 | Files that history tools listed wait in a queue, newest kept up to the limit, and are copied before the next computer tool. A new machine forgets what was copied. | T:302-342 |
| T43-14 | Browser routing through a person's computer: call `configure_browser_egress` of the provider with the route that ACC-15 gives, or none. A route is given only when the person approved it, the run's trigger is allowed, the bot is in its scope, and the device is connected and approved. The check has 2 seconds. A check that fails gives no route and the warning `browser_routing.preflight_failed`; the run goes on. Only a stop of the run passes through. | `packages/adapters/src/computers/browser-egress-run.ts:1-99` |
| T43-15 | Save at the end of a turn when the computer is dirty. Not while a person holds the screen. A turn continued from its saved state saves only when the computer still runs and nobody holds it. | K:250-440 |
| T43-16 | Shared computer: at most one save in 30 minutes, under the lease `team-home-checkpoint` (60 s, MTG-1), only when no other bot has a live lease and nobody holds the screen. The claim is `suspending`, so a start waits. Skipped saves are left to the idle loop. | W:518-621 |
| T43-17 | A failed save at the end does not fail the run: log `computer.checkpoint_failed`, post the note of TOOL-29, go on. | W:518-621 |
| T43-18 | Errors of a start, as the model or the run sees them: busy → the run waits (T43-6) and then is tried again; `RecoveryRequired` → its constant text as a tool error; `AllowanceUsed` → the run fails with the BIL-14 text; not reachable → tried again by the job. | `packages/adapters/src/runs/lifecycle/run-fail.ts` |

## Access

The computer is `bots.computerId` of the run's bot, or the member computer of a private chat (ORG-22). Nothing from the model names a computer. `sourceless` files: only artifacts of the run's space.

## Transactions and order

T43-2 is one transaction; the lock order bot → computer is the same everywhere in this plan. Machine calls have no open transaction. `release` runs after the run was settled, also when it failed.

## Build steps

1. `computer_leases.rs` and `leases.rs`. 2. `start.rs`. 3. `files.rs`. 4. `save.rs`. 5. Wiring and release in every way out of a run.

## Acceptance tests — `bins/worker/tests/pg_run_computer.rs`, fake provider

1. Two bots, one shared computer: the second waits and starts within 5 s of the release. 2. Ten waiters: never two holders. 3. Worker dies: after 5 minutes the next one gets a higher fence; the old one cannot renew. 4. Helper and person wait: the person's run first. 5. The bot gets another computer while its run waits. 6. Maintenance begins between the try and the lock. 7. Three tools at once: one start. 8. Cancel during the wait, during the start, during the save: lease released, row not `booting`. 9. A run without computer tools starts nothing and writes no lease. 10. Files: current, recent, 41 listed ones, a removed one. 11. Save conditions, one test per condition of T43-15 and 16. 12. Own computer: no lease row.
TypeScript: `packages/adapters/src/computers/{lease-signals,subagent-computer}.postgres.test.ts`.

## Traps

- The heartbeat renews two leases. If the run's renewal fails, do not renew the computer's.
- `SKIP LOCKED` returning no row means busy, not "computer does not exist".

## Open points

- None.
