# MEM-31 · Changing a routine, and the approval for the owner's own computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-18, MEM-20 (watch comparison and validation); ACC-13 (`paired_since`) for `useComputer` |
| Grade | **C**: who may change what, and an approval that opens a person's own computer. The tests marked † must exist and fail before the implementation. |
| Size | 3 procedures; about 900 new lines without tests |
| Files you may create or edit | create `bins/api/src/routines_pg/{update,owner_computer}.rs`, `crates/core/src/routines/{update_rules,owner_computer}.rs`, `bins/api/tests/pg_routine_update.rs`; edit `crates/db/src/routines/write.rs`, `bins/api/src/routines_pg/mod.rs`, `bins/api/src/rpc_rrsm.rs` (only the arms `update`, `pause`, `resume`) |
| Shared lines | module lines in `crates/core/src/routines/mod.rs` |

## Scope

`routines.update`, `routines.pause`, `routines.resume`; the check that decides whether a routine may use its owner's computer. The same check runs at the start of a run: TOOL-39 calls `owner_computer::refusal`.

## Today in Rust

`rpc_rrsm.rs` `pg_routines_update` (1881), `pg_routines_set_active` (2129), `changes_routine_configuration`, `adds_inbound_trigger`. Owner and creator checks are right; U4 to U13, the conditional write and `useComputer` are missing. `pause` and `resume` do not exist in the TS contract: keep them as `update` with only `active`.

## Tables

`routines`, `bots`, `threads`, `agent_skills` (read), the paired-computer table through ACC-13.

## Behaviour

R = `/home/michel/projects/rakazo/apps/api/src/routes/routines.ts`, TR = `packages/adapters/src/routines/routine-triggers.ts`, OC = `packages/adapters/src/routines/routine-owner-computer.ts`, N = `routine-notice.ts` beside it. Checks in the order of the rows; the first that fails answers.

| Id | Rule | TS |
|---|---|---|
| U1 | Routine visible to the actor, bot not archived: else 404. | R 300-309 |
| U2 | Not the owner and any field other than `active` is given: `FORBIDDEN` `Only the routine's owner can change it.` A field given with its old value counts as given. | R 310-317 |
| U3 | A webhook or GitHub trigger that is newly on, or new email senders, and the routine's **owner** is not the bot's creator: `FORBIDDEN` with the text of MEM-18 C3. New email senders: MEM-18 C5. | R 328-343 |
| U4 | Conditions that were sent are checked against the triggers after the change (MEM-18 G1). | R 344-354 |
| U5 | Conditions that are stored: a trigger that goes takes its condition with it; another chat app drops the chat condition unless one is sent; a replaced watch drops its condition unless the new one can have one. No change → the column is not written. A stored value that cannot be read stops only the change that needs it. | TR 114-146; R 355-360 |
| U6 | Model: both or neither, `Model provider and model id must both be set or both cleared`; level without model, `Pick a model for this routine first`; no model → level null; another model without a level → level null. Usable check only when the model changed. | R 361-390 |
| U7 | An unreadable stored watch still counts as the trigger until it is replaced. | R 391-392 |
| U8 | A watch that was sent is validated, except an MCP watch with the same event. | R 393-413 |
| U9 | In this order: no trigger, the text `ROUTINE_TRIGGER_REQUIRED`; watch together with crons, `A change trigger checks on its own interval; remove the schedule`; one-time marker with other crons, `A one-time schedule can't be combined with other schedules.`; active one-time: was not one before, `One-shot schedules must be created from chat.`; has run, `This one-shot already ran.` | R 414-443 |
| U10 | End: not sent → moved with the zone (MEM-18 E4); null → none; else the instant. | R 449-454 |
| U11 | Next date. Inactive: null. Watch: now + 2 s when it was off, the watch or its condition changed, or it has no next date and did not end, or its end changed; else kept. One-time: `runAt` or the stored date. Crons: computed again when turned on, crons or zone changed, or active without a next date as above; limited by the end only when the routine was on its last run; else kept. | R 444-466, 485-497 |
| U12 | `runAt`: needed when an active one-time routine never ran and has no date, `Add a run time for this one-shot.`; not a future date, `Run time must be in the future.`; sent in any other case, `A run time is only for one-shots that have not run yet.` | R 467-484 |
| U13 | Then MEM-18 E3. | R 498-515 |
| U14 | `inChat` is stored as false when the routine has a watch. | R 516-517 |
| U15 | Write, in one statement, only if: id, bot not archived, `"updatedAt"` as read, and also the three model fields as read when one was sent, `"nextRunAt"` as read when it is written, `active` as read when `active`, the schedule, the watch or its condition changes. No row: routine still there → 409 `Routine changed; retry.`; else 404 `Not Found`. | R 534-590, 606-623 |
| U16 | Explicit `active` sets `"resumeOnRestore"` false. Turning on clears `"failurePaused"` (trigger, MEM-18 K1). `"watchState"` becomes null when the watch changed and it is neither the same MCP event nor the same restock address and variant. | R 560-590; `schema.prisma:2046` |
| U17 | After the commit: event `routine.updated` `{routineId, active}` in the bot's chat, not for a private routine on a shared bot; signal `routines`; `routine.wakeup` or its cancellation through MEM-19's helper. | R 624-645 |
| U18 | Notice only when a field of N 50-69 changed: `enabled` or `disabled` when `active` changed, else `updated`. | R 646-653; N 40-80 |

### The owner's computer

| Id | Rule | TS |
|---|---|---|
| A1 | Fingerprint = lower-case hex SHA-256 of the UTF-8 prompt; none when MEM-24 `expand` with the owner's skills changes the prompt. | OC 9-25 |
| A2 | `useComputer: false` stores null. `true` needs `prompt` in the same call: the text the owner saw. Without it, or without a paired computer: `This routine can't use your computer.` | R 124-128, 518-532 |
| A3 | `refusal`, first match: runs in the chat; has a watch; owner, bot's creator and person are not the same; its chat is a group; the bot has a routine with a webhook, GitHub, chat or email trigger (private ones of others count, this one after the change counts); no fingerprint; stored hash differs. | OC 36-110; R 129-149 |
| A4 | Texts: event routines `A bot with webhook, email, git or chat app triggers can't use your computer.`; no fingerprint `A routine that uses a skill can't use your computer.`; else the text of A2. | R 150-161 |
| A5 | The write runs in a transaction that first takes `pg_advisory_xact_lock(hashtext('routine_computer'), hashtext(<owner id>))` and checks the pairing again. The triggers on `user_devices` take the same lock when a computer is paired, revoked or deleted and clear the hashes of that owner. | OC 27-35; R 591-605 |
| A7 | In the same transaction, before the write: `UPDATE routines SET "computerPromptHash" = NULL` for this routine. Without it the trigger of MEM-18 K1 (a) would drop a fresh approval whose hash equals the stored one when the same call renames the routine. | R 602-604 |
| A6 | For a run: its routine, its owner, its bot; trigger `routine`; the hash compared with the task's decrypted prompt; a missing chat counts as a group. A refusal is logged with its name, never with the text. | OC 112-162 |

## Access

U1 to U3. Another member may only turn a routine on and off.

## Transactions and order

Read, check, one conditional write. With `useComputer: true`: lock → pairing → A7 → write, one transaction. No network call after the write started; U8 may call out before it.

## Build steps

1. `update_rules.rs`: pure `plan(existing, input, now) -> Result<Change, RuleError>` for U4 to U14. 2. `owner_computer.rs`. 3. Conditional write in `write.rs`. 4. `update.rs`, then `pause` and `resume` through it.

## Acceptance tests

1. † A member sends `active` and the unchanged name: 403, nothing stored; only `active`: stored, the owner stays. 2. † A member who owns a routine on another's bot adds a webhook: 403. 3. † `useComputer` with each of the seven reasons of A3, and its text. 4. † The computer is unpaired between check and write (second connection holds the lock): refused, hash null. 5. † Prompt changed without `useComputer`: hash null. With it: hash of the new prompt. Renamed only: hash null; renamed with `useComputer: true` and the same prompt: the hash stands. (A7) 6. A tick fires between read and write: 409 and the next date is not set back. 7. Two edits at the same time: one 409. 8. Webhook removed: its condition is gone; chat app changed: the chat condition is gone, with a sent one it is there. (U5) 9. All texts of U9 and U12. 10. Zone changed from Berlin to New York: the end keeps its wall clock. 11. Same MCP event with another interval: state kept. Another event: state null. 12. Same restock address, other variant: state null. 13. Save without any change: no message in the chat; only `active`: `enabled`. 14. Archived bot: 404.

## Traps

- "As read" for `"updatedAt"` compares milliseconds. Write `"updatedAt"` with millisecond precision everywhere, or the comparison never matches.
- `null` and "not sent" are different for `watch`, `messageProvider`, `emailSenders`, `modelProvider`, `modelId`, `thinkingLevel`, `endsAt`.
- Compare JSON by value with sorted keys, not by text.

## Open points

None.
