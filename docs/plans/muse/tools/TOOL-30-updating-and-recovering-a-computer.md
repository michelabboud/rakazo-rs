# TOOL-30 · Updating and recovering a computer on request

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-27 (`replace`), TOOL-29 (`schedule_sleep`, notes), TOOL-32 (release of the screen), TOOL-13, TOOL-14 |
| Grade | B |
| Size | 5 procedures, 1 job, 1 sweep · about 1,000 new lines without tests |
| Files you may create or edit | new: `crates/computers/src/{update,update_handback}.rs`, `crates/db/src/computer_updates.rs`, `bins/worker/src/computer_update.rs`, `bins/worker/src/sweeps/computer_updates.rs`, `bins/api/src/rpc_computer_updates_pg.rs`, `bins/worker/tests/pg_computer_update.rs`, `bins/api/tests/pg_computer_update_rpc.rs` |
| Shared lines | areas blocks of `jobs.rs` and `sweeps/mod.rs`; allow list: `computer/{update,recover,updates,dismissUpdate,releaseInterrupted}`; module lines |

## Scope

The five procedures of the shared lines; job `computer.update`; the sweep for updates that stopped. The server's own update (`updater/*`) is TOOL-35.

## Today in Rust

T2 writes a row into `computer_updates` (`pg_access.rs`, `scoped_write`), lists and hides them. Nothing does the work. Replace these arms; keep T2's lookup.

## Tables

`computer_updates` (`id`, `computerId`, `botId`, `action` `update`/`recover`, `status`, `stage`), `computers` (`maintenanceId` = id of the update), `computer_execution_leases`, `bots`, `runs`, `events`, `spaces`.

## Behaviour

`U` = `packages/adapters/src/computers/computer-update.ts`, `C` = `apps/api/src/routes/computer.ts`.

| Id | Rule | TS |
|---|---|---|
| T30-1 | States: `queued` → `running` → `completed` or `failed`; `reserving`, `revoking`, `revoked` while the person's own control is given back; `interrupted`; `dismissed`. | U:37-46, 194-204 |
| T30-2 | Both procedures: first use makes a member's own computer; another person holds the screen → `Someone else is using this computer`; the kind cannot do it → 400 `Computer update is not available on this device` or `Computer recovery is not available on this device`. `recover` with another `expectedComputerId`: 409 `The computer changed. Check its status before trying again.` | C:301-351; `apps/api/src/computers/computer-control.ts:323-329` |
| T30-3 | **Reserve**, one transaction with the computer locked. `recover` while `suspending`: 409 `The computer is still shutting down. Try again after it stops.` Another control lease: busy. Own control: it is parked. Then the row, then the conditional change `maintenanceId` = id: no maintenance, not `booting`/`suspending`, no control, no live execution lease, the bot still on it, no bot of it busy or changing its computer; on a member's computer no run that holds the queue. Refused: busy, with one log line that names the reason. Earlier `failed` rows become `dismissed`. | U:48-82, 109-241 |
| T30-4 | **Giving back own control** between two transactions: `reserving` → `revoking` → the machine ends the control → `revoked` → control cleared → expiry job cancelled, recording ended → `queued` → event `computer.takeover.released`. Each step is conditional on the state before. Each failure has its way back (control returns, or the maintenance mark goes): table below. | U:243-360, 384-564 |
| T30-5 | Job queued after the commit; a queue that fails is not an error. Answer: the cited view. The change of list is announced even after a refusal. | U:84-107, 360-371; C:310-321, 346-350 |
| T30-6 | **Job.** A space that is being deleted takes no work: the row stays `queued`. `queued` → `running` once; a second delivery does nothing. Heartbeat every 30 s; a lost row stops the work. | U:566-598 |
| T30-7 | `replace` (TOOL-27) with the mode, the bot's owner as the user, and each progress word stored as `stage` (`saving` of a recovery is stored as `preparing`). | U:599-627 |
| T30-8 | End: state and free mark in one transaction. Space deletion in between: back to `queued`. Too large to save and still running: `failed` and note T29-30. Outages and a used allowance: a warning; everything else an error line. The next look of TOOL-29 is scheduled. | U:628-723 |
| T30-9 | **Sweep.** `queued`: job again. `running` without change for 10 min → `interrupted`. `interrupted` for 60 min → `failed`; `suspending` with a machine → `quarantined`, else `booting`/`suspending` → `error`; mark freed. `reserving`/`revoking` for 10 min → `failed`, control returns if still parked. `revoked` → `failed`, control cleared. 100 rows. | U:725-845 |
| T30-10 | `updates`: rows `queued`, `running`, `interrupted`, `failed` of the space's computers with a bot that is not archived, and of the person's own computers; newest first. `dismissUpdate`: only `failed`, same visibility; `{ok: true}` always. `releaseInterrupted`: 403. | C:123-131, 352-388 |

Ways back (U lines in brackets): mark `revoking` not written → undo (254-261); machine refuses → undo (278-287); `revoked` not confirmed → release completely (288-316); control not cleared → abandon or undo (324-342); `queued` not written → drop the mark (350-357). "Undo" returns control to the person and deletes the row; if that fails, the row becomes `dismissed` and the mark is freed (384-429).

## Access

T2's lookup; T30-10 for lists.

## Transactions and order

Computer locked first, then the update row. No call to the machine inside a transaction.

## Build steps

1. `computer_updates.rs`: one function for each state change. 2. Reserve without control. 3. Giving back control. 4. Job. 5. Sweep. 6. Procedures.

## Acceptance tests

Port `packages/adapters/src/computers/computer-update*.test.ts` and the update cases of `apps/api/src/computers/router-computers.test.ts`. Named: two people press Update; a run starts during the reservation; each way back once; worker dies while `running`; second delivery; space deletion before and during; member sees only own computers.

## Traps

- `maintenanceId` is set here **and** by T2's old code with another meaning. After TOOL-27 only ids of this table and operation ids of `replace` are there.

## Open points

None.
