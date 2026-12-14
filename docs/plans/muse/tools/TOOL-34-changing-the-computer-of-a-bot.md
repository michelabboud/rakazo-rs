# TOOL-34 · A bot moves between the shared and its own computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-27, TOOL-29, TOOL-32, BIL-5 (limit of computers; until then no limit) |
| Grade | B |
| Size | 1 procedure · about 450 new lines without tests |
| Files you may create or edit | new: `crates/db/src/bot_computer.rs`, `crates/computers/src/switch.rs`, `bins/api/src/rpc_bot_computer_pg.rs`, `bins/api/tests/pg_bot_computer.rs` |
| Shared lines | allow list `bots/setComputer`; module lines |

## Scope

`bots.setComputer`, as a library function that `update_bot` (TOOL-21, TOOL-28) calls too.

## Today in Rust

Memory form in `rpc_bots2.rs`. T4 made the rows of computers for copied bots: reuse its insert.

## Tables

`bots` (`computerId`, `computerSwitching`), `computers`, `computer_execution_leases`, `runs`, `computer_runs`.

## Behaviour

`W` = `packages/adapters/src/computers/bot-computer-switch.ts`.

| Id | Rule | TS |
|---|---|---|
| T34-1 | Right to change the bot, checked before and again under the lock. No computer: 404. | W:38-47 |
| T34-2 | Same mode: no switch; the answer is the bot. | W:41-44 |
| T34-3 | Computer locked; `computerSwitching` set only if it was not and no maintenance is there; else 409 `The computer is busy; try again in a moment.` It is always cleared at the end. | W:45-54, 86-91 |
| T34-4 | A run of this bot that is active and uses the computer: 400 `Stop the bot first`. This bot's screen is in a person's hands: 400 `Release the computer first`. | W:56-63 |
| T34-5 | Leaving an own computer that runs: save and stop (TOOL-27); leases of the bot end; row of a stopped computer that keeps its machine; record `stopped`; a recording ends. A save that fails stops the switch. | W:64-80 |
| T34-6 | The change, one transaction with repeats: find or make the computer record of the new mode with the kind of the old one; owner of a shared one = `teamComputerUserId`, of an own one = the bot's creator, whoever asked; check the right once more under the lock; write `computerId`. The shared one counts for the plan's limit (BIL-5). Files are not moved between computers. A private bot answers in the viewer's form. | `packages/db/src/bots/bot-repository.ts:856-889` |
| T34-7 | Bot removed meanwhile: 404. After a real switch the signal `browserRouting` goes to the space. | W:82-85; `apps/api/src/routes/bots.ts:532-548` |
| T34-8 | The old own computer stays, so that switching back finds its files. Deleting computers for good is ORG-22's job. | `apps/api/src/computers/computer-deletion.ts:21-55` |

## Access

The owner's and administrators' rule of `bots.update` in Rust.

## Transactions and order

Mark → save and stop outside a transaction → change → clear the mark. A process that dies leaves the mark: the pass T29-35 clears marks whose bot did not change for 60 min; put that statement into `bot_computer.rs` and call it there.

## Build steps

1. Repository. 2. Switch with the fake provider. 3. Procedure.

## Acceptance tests

Port the `setComputer` cases of `apps/api/src/bots/router-bots-groups.test.ts` (from line 948) and `private-conversations.postgres.test.ts` (line 242). Named: a run starts between mark and change; two switches at once; save fails; private bot; member without the right; process dies.

## Traps

- TOOL-15 refuses to start a computer for a bot with the mark set.

## Open points

- `computer-model-settings.ts` (model for computer use) is not here: choosing it belongs to MOD-10 and MOD-19, pinning it in a saved turn to TOOL-10.
