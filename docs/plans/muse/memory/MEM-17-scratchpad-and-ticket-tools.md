# MEM-17 · Scratchpad and tickets: ten tools, and what a run is told

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the scratchpad repository (task T6, `crates/db/src/scratchpad.rs`), the tickets repository (task MUSE1), MEM-9 (place of the blocks), TOOL-1 |
| Grade | **B**: a ticket write starts a run of another bot |
| Size | 10 tools, two context blocks, the assignment wake; about 1,200 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/scratchpad.rs`, `bins/worker/src/run_tools/tickets.rs`, `bins/worker/src/run_context/open_work.rs`, `crates/db/src/ticket_wake.rs` (only if MUSE1 has no such function), `bins/worker/tests/pg_run_open_work.rs`; edit `bins/worker/src/run_context/{mod,pg}.rs` (insert two blocks), `crates/db/src/scratchpad.rs` and MUSE1's ticket repository only to add `*_in(&mut Transaction, …)` forms and a member filter |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `mod scratchpad;` `mod tickets;` and two lines between `// areas:start` and `// areas:end`; `crates/db/src/lib.rs`: `pub mod ticket_wake;` if created |

## Scope

`scratchpad_list`, `scratchpad_add`, `scratchpad_update`, `scratchpad_complete`, `scratchpad_remove`, `board_tickets`, `ticket_get`, `ticket_create`, `ticket_update`, `ticket_comment`; the open-scratchpad block, the referenced-tickets block; the run that an assignment starts. The RPC procedures of both areas are T6 and MUSE1. `task_catalog` is MEM-25.

## Today in Rust

No tool and no block. Before writing, open T6's and MUSE1's repositories and list which function serves which rule; add only what is missing.

## Tables

`scratchpad_items` (`"memberUserId"` null = the bot's shared notes); `boards`, `tickets`, `ticket_comments`; for the wake `tasks` (`prompt` sealed), `runs`, the worker's run copy and queue row, as any other run start in `crates/db/src` writes them.

## Behaviour

Below `/home/michel/projects/rakazo/packages/adapters/src/`: S = `tasks/scratchpad-tools.ts`, K = `tasks/ticket-tools.ts`, W = `tasks/ticket-wake.ts`, SC = `runtime/context/scratchpad-context.ts` with `.prompt.ts`, TC = `tasks/ticket-context.ts` with `.prompt.ts`, D = `tools/builtin-work.tool-definition.ts`, L = `runs/tools/run-tool-selection.ts`. Names, descriptions and schemas: copy D 210-379. "Error text" = a normal result `{error: "<text>"}`.

### Offer

| Id | Rule | TS |
|---|---|---|
| O1 | None of the ten in a run from a messaging channel, in a run that only made a bot, or in a routine on its owner's own computer. | L 320, 370, 376-395 |
| O2 | The five ticket tools only with the lab `board`: in the deployment's labs or the labs of the bot's creator. | L 345-346; `runs/assembly/run-assembly-records.ts:246-254, 351-352` |
| O3 | In a private chat `ticket_create`, `ticket_update`, `ticket_comment` are not offered. | L 188-196 |
| O4 | `scratchpad_list`, `board_tickets`, `ticket_get` are read only and parallel; the rest are sequential effects. | L 55-89 |

### Scratchpad

Owner of every call: space, bot, and the private chat's member or null. An item of another owner is not found.

| Id | Rule | TS |
|---|---|---|
| S1 | Item: `{id, botId, title, status, notes, createdAt, updatedAt}`; an unknown stored status is shown as `open`. | S 25-43 |
| S2 | `scratchpad_list`: status open and parked, with `includeDone` all; newest `updatedAt` first, then newest `createdAt`. `{items}`. | S 45-71, 227-244 |
| S3 | `scratchpad_add`: trimmed title and notes, status default `open`. Checks in this order: `title is required.`, `title must be at most 200 characters.`, `notes must be at most 4000 characters.`, `status must be open, parked, or done.` `"userId"` = the run's user. `{item}`. | S 73-114 |
| S4 | `scratchpad_update`: `itemId is required.`, `Scratchpad item not found.`, `title cannot be empty.`, the limits of S3 in the order title, status, notes, then `Provide title, status, and/or notes to update.` Missing fields stay. `{item}`. | S 129-182 |
| S5 | `scratchpad_complete`: S4 with status `done`. | S 184-199 |
| S6 | `scratchpad_remove`: `{ok: true, itemId, title}`; the two first texts of S4. | S 201-225 |

### Tickets

| Id | Rule | TS |
|---|---|---|
| T1 | `board_tickets`: an unknown status gives `status must be one of todo, doing, review, blocked, done, closed.` Archived ones only with `archived: true`. Without a status, closed ones are left out, but not from the archived list. Filter `ownerBotId`. | K 38-42, 134-166 |
| T2 | Pages of 50 by `createdAt`, then id, newest first. Cursor = base64url without padding of `<createdAt ISO>|<id>`; unreadable: `cursor is invalid.` | K 63-88, 164-165 |
| T3 | Row: id, ref, title (200), description (200, cut with `…`), status, priority, assigneeBotId, updatedAt, archivedAt when set. | K 90-122 |
| T4 | The whole JSON stays within 12,000 UTF-16 units including the cursor; the page ends earlier if needed. If the first row alone does not fit, its ref is its id. | K 167-197 |
| T5 | `ticket_get`: by reference, then by id. `ref is required.`, `Ticket <ref> not found.` `{ticket, comments}` with all comments, oldest first. | K 200-213 |
| T6 | `ticket_create`: owner = `ownerBotId` or the bot itself; default priority `normal`; number from the board's counter. `"createdByBotId"` the bot, `"createdByUserId"` the run's user. | K 215-259 |
| T7 | An owner bot must be an unarchived bot of the space that belongs to the **run's user**, else `Unknown bot.` | K 43-59 |
| T8 | `ticket_update`: T7 for a given owner; only given fields change; `priority` null means `normal`; first archive time is kept; status `done` or `closed` sets `"completedAt"` once, any other status clears it. Unknown: `Ticket not found.` | K 261-316 |
| T9 | `ticket_comment`: author = bot and run's user; also sets the ticket's `"updatedAt"`. | K 334-371 |
| T10 | Input errors: `<field>: <text>` joined by `; `, with `ownerBotId` for the assignee and `id` for the ticket. Limits: title 200, description 20,000, comment 10,000. | K 28-36; `packages/contracts/src/artifacts/board.ts:23-28` |
| T11 | After every write: the board signal of MUSE1. | `tasks/ticket-changes.ts:21-30` |

### Assignment wake

| Id | Rule | TS |
|---|---|---|
| W1 | Wake the assignee when it is not the acting bot and: the ticket is new; or the owner changed and the ticket is not archived; or it was restored and the assignee belongs to the run's user. Never after a comment. | K 251-257, 308-330 |
| W2 | In a new look at the rows: ticket still assigned to this bot, not archived, status neither done nor closed; bot in the space, not archived, with a shared chat (a private bot has none: no wake); lab `board` on for the bot's creator. Else nothing. | W 18-37 |
| W3 | Task and run, both queued, in the bot's shared chat, for the bot's creator, trigger `tickets`, no source message, prompt `Work on ticket <PREFIX>-<n>. Read it with ticket_get. Keep progress in ticket comments and update its status with ticket_update. Use ask or approval cards when user input is needed.` | W 38-61; `runs/wakeups/wakes.prompt.ts:1-3` |

### What a run is told

| Id | Rule | TS |
|---|---|---|
| C1 | Scratchpad block: open items of the owner, the first 40, and the number of parked ones. Nothing when both are zero. At most 4,096 bytes. Every item keeps its title; notes share what is left, the short ones in full; texts and order as SC 37-99. | SC 18-99 |
| C2 | Its place is the `openScratchpad` field or the instructions, MEM-9 R7. Not in the runs MEM-9 gives no memory. Secrets are replaced before it is placed. | `runs/assembly/run-assembly-history.ts:297-303`; `runs/turn/run-model-turn.ts:178-184` |
| C3 | Ticket block: only with O2 and C2's runs. References of this board's prefix in the task prompt, any case, not inside a longer word or number, in order, once each. | TC 8-46; `run-assembly-history.ts:304-309` |
| C4 | For each found ticket: ref, status, archived, title, assignee's name, last comment, escaped, at most 4,096 bytes in all; the line that does not fit is cut and the list ends. Always in the instructions, after the scratchpad's place. | TC 48-92 and its `.prompt.ts`; `run-instructions.prompt.ts:562-564` |

## Access

Scratchpad: owner in every statement. Tickets: the run's space in every statement. A board is shared by the whole space; that is why private chats cannot write to it (O3).

## Transactions and order

- Each write is one transaction with TOOL-1's effect receipt: ticket row `FOR UPDATE`, or the board row for the number, then the change, and **in the same transaction** the wake's task, run and queue row. TS writes the wake after the commit; here a crash cannot lose it.
- Scratchpad update and remove: one statement with the owner in its condition; no row is S4's second text.
- The wake takes no lock on the other chat's thread.

## Build steps

1. Repository additions. 2. `ticket_wake.rs`: `wake_assignee_in(tx, ring, queue, space, ticket, bot, deployment_labs) -> Option<RunId>`; let MUSE1's handlers call it if they leave the wake open, and say so in the report. 3. Both tool files. 4. `open_work.rs`: pure `scratchpad_block(items, parked, max)` and `ticket_block(entries, max)`, and the two loads.

## Acceptance tests

1. Offer table: private chat, shared chat, channel run, routine on the owner's computer, lab on and off, lab on for the run's user only (off). (O1-O3)
2. Every text of S3 to S6 and T1 to T10 once.
3. A member's private notes: absent in the shared chat and in another member's chat, by list and by id. (Scratchpad owner)
4. 120 tickets with long descriptions through the cursor: each once, no answer over 12,000 units; one ticket edited between pages is still found. (T2, T4)
5. Create for another own bot: one queued run with the prompt of W3. For oneself: none. For another member's bot: `Unknown bot.`, no row. (T6, T7, W1)
6. Update matrix: reassign, reassign and archive, restore, restore of a ticket of another member's bot, status done, comment. (W1, W2)
7. Two runs create at the same time: two numbers. Crash after the commit, again: one ticket, one wake.
8. Block for 45 open items, one note of 5 KB, 3 parked: all texts, 4,096 bytes, no split character. (C1)
9. Prompt with `rak-12`, `RAK-12`, `XRAK-12`, `RAK-120`, `RAK-9`: 12, 120 and 9 in this order. (C3)
10. A title with `</scratchpad_open>` is escaped.

## Traps

- "Run's user" in T7 is the run's person, also when the bot belongs to someone else.
- T4 counts UTF-16 units, C1 and C4 count bytes.
- A ticket reference in an attachment or in history does not count, only the task prompt.

## Open points

None.
