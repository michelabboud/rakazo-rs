# ORG-10 · Archive, restore and remove a group; the rows no foreign key removes

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-34 (`run_teardown`, `run_stop`, the methods of `ComputerSupervisor`), T2, T4, ORG-4; MEM-8 for rule R5 |
| Grade | **B** (ends running work, deletes rows) |
| Size | 3 procedures and the shared removal; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/row_cascade.rs`, `crates/db/src/groups.rs`, `bins/api/src/rpc_groups_pg.rs`, `bins/api/tests/pg_group_lifecycle.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod row_cascade;` `pub mod groups;` · `bins/api/src/lib.rs`: `mod rpc_groups_pg;` · `bins/api/src/app.rs` `build_router`: in PostgreSQL mode merge `rpc_groups_pg::router(pool, supervisor.clone())` instead of the group routes of `rpc_vault2` · `bins/api/src/pg_procedures.rs`: `groups/archive`, `groups/restore`, `groups/remove` |

**G** = `packages/db/src/spaces/groups.ts`, **RB** = `apps/api/src/routes/bots.ts`.

## Scope

1. `row_cascade`: what the foreign keys do not remove (rows of the worker, share secrets, names of stored files). ORG-7, 21, 22 and the account deletion use it.
2. `/rpc/groups/archive`, `restore`, `remove`.

Not in it: cancelling the runs and stopping their computers (ORG-34, used here), the other group procedures (ORG-9), `threads/stop` (ORG-15), messages to a working bot (ORG-12).

## Today in Rust

- ORG-34: `run_teardown::{active_conversation_runs, cancel_runs, delete_transient_events}`, `run_stop::stop_runs`, `ComputerSupervisor::{cancel_run_work, release_screen, destroy}`.
- `store_pg.rs` `delete_thread_rows` deletes only messages, reads and the thread row. `artifact_storage.rs` `remove_bytes` deletes a stored file.

## Tables

Read and written: `chat_groups`, `chat_group_members`, `threads`, `runs`, `rakazo_runs`, `rakazo_jobs`, `events`, `computer_execution_leases` (`computerId`, `botId`, `runId`, `fence`, `expiresAt`), `computers` (`homeKey`, `kind`, `providerRef`, `userId`), `bots.archivedAt`, `routines`, `artifacts`, `pages`, `page_images`, `secrets`.

**What the database does.** Deleting a group removes its members, thread, artifacts and pages; a thread takes its messages, events, reads, runs and tasks with it; `routines.threadId` becomes null. Do not delete these by hand. Outside the foreign keys are: `rakazo_runs` (`thread_id`, `bot_id`, `space_id`), `rakazo_jobs` (key `run:<id>`), the share secrets of pages (`pages.shareSecretId` becomes null, the row in `secrets` stays) and the files.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| A1 | `archive`: group missing or in another space: 404 "Resource not found". Runs of ORG-34 T1 are cancelled, the transient events of these runs deleted (`thread.progress`, and `thread.meta` with exactly `{"activity":{"thinking":true}}` or `false`), `archivedAt` = now, `pinned` = false. `stop_runs`. `{ok:true}`. | G:552-591; `packages/db/src/threads/events.ts:116-125` |
| A2 | `archive` of an archived group: cancelled runs of the conversation that still have a lease later than the epoch get `stop_runs` again, `{ok:true}`. None: 404 "Resource not found". | G:265-278, 564 |
| A3 | `restore`: every archived member bot comes back with the group, in member order, all or nothing. A bot with a computer counts against the limit of the computer's owner; over it: the answer of `bots/restore` in the same case, nothing restored. Then `archivedAt` = null. No check of the number of members. `{ok:true}`. | G:603-629; `computers.ts:332-371` |
| A4 | After `restore`: the caller's own routines of these bots that archiving had turned off go on again, each with its next time from now; one-time routines stay off. Signal `routines`. | RB:766-773; `apps/api/src/routines/routine-resume.ts:50-96` |
| A5 | If one of the bots is shared as a template: signal `botTemplates` on the scope `deployment:model`. | RB:299-301, 772 |
| R1 | `remove`: any member; archived groups too. A group without members: 404. The runs of ORG-34 T1 are cancelled first. | G:631-668 |
| R2 | The share links of the group's pages end: pages set to `visibility` `private`, `shareTokenHash` null; their secret rows deleted. | G:676; `packages/db/src/artifacts/page-shares.ts:12-28` |
| R3 | Then the keys of the stored files are read, the worker's rows of the thread deleted, and the group row; the database removes the rest. Routines that pointed to the thread keep existing with `threadId` null. | G:678 |
| R4 | After the commit, in this order and each one even if an earlier one failed: `stop_runs`; purge of learned memory (R5); stored files of the artifacts and page images; tokens of share links in a remote secret store. Failures are logged. `{ok:true}`. | RB:775-812 |
| R5 | The memory service of the space forgets this conversation for every current member and every bot that ever ran here, generations `max(0, g-1)` and `g`, with `g` the thread's `historyCompactionGeneration`: `purge_cleared_conversation` of MEM-8, target `Group`. Bots and `g` are read before the delete. | RB:780-791; `packages/adapters/src/memory/conversation-memory-cleanup.ts:13-92` |

## Access

Every member of the space, guests included, for all three. The routines of A4 are only the caller's own.

## Transactions and order

- Group `FOR NO KEY UPDATE` → thread `FOR UPDATE` → (only `remove`) group `FOR UPDATE` → runs. Runs always in the order of their ids.
- `restore`: group → per bot, sorted by member order: advisory lock of the quota with seed 1 (`hashtextextended(<owner id>, 1)`) → count → bot row.
- No network inside a transaction.

## Build steps

1. `crates/db/src/row_cascade.rs`: `delete_worker_rows(tx, WorkerRows::{Threads(&[String]) | Bot(&str) | Space(&str)})`; `end_page_links(tx, PageFilter) -> PageRemains { image_keys, share_secrets }` (R2; the update also locks the pages, so a link made at the same time is not missed); `delete_groups(tx, &[String]) -> GroupRemains { artifact_keys, pages: PageRemains }`. No statement on a table that a foreign key empties.
2. `groups.rs`: `archive`, `restore`, `remove`; handlers.
3. Memory (R5): call MEM-8. If it has not landed, leave one line `// Seam: MEM-8 purge_cleared_conversation` and report it.

## Acceptance tests (`bins/api/tests/pg_group_lifecycle.rs`)

1. Archive a group with a queued, a running and a waiting run: all `cancelled` in both tables, jobs gone, checkpoint and waiting approval closed, the fake supervisor saw `cancel_run_work` and `release_screen` for the running one, the lease is at the epoch with its fence kept. (A1)
2. Archive again with a lease left: stopped again. Archive again without: 404. (A2)
3. Helper run of the conversation, on its own thread: cancelled. A run of the same bot in its own chat: untouched. (A1)
4. Restore with two archived bots: both back; over the computer limit: neither, and the group stays archived. (A3)
5. Routines: the caller's own go on with a wakeup job, another member's stay off, a one-time one stays off. (A4)
6. Remove: no row of this group and thread is left in `chat_group_members`, `threads`, `messages`, `events`, `runs`, `tasks`, `rakazo_runs`, `rakazo_jobs`, `artifacts`, `pages`, nor the share secret; another group with the same bots is complete; a routine that pointed here has `threadId` null. (R1 to R3)
7. Remove with an artifact, a page image and a share link: files gone from the disk, the link answers 404. The supervisor fails: the files are gone all the same, `{ok:true}`. (R2, R4)
8. Former member, other space, signed out: 404, 404, 401, nothing changed.

## Traps

- After the delete nothing tells which runs, files and secrets belonged to the group. Read first, then delete.
- A routine that A4 turns on again goes through the same triggers as any update; do not reset by hand what they reset.

## Open points

- `SANDBOX_MAX_COMPUTERS_PER_USER` is read in `rpc_computer2.rs:1656`. If T4's `bots/restore` does not check the limit yet, put the check into `crates/db/src/groups.rs::restore_bot` and report it; ORG-22 uses the same function.
