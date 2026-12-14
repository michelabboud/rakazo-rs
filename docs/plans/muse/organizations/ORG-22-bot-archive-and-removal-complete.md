# ORG-22 · Archive, restore and remove a bot with its work, computer and files

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T4 (the three procedures with their checks), ORG-34 (`run_teardown`, `run_stop`, trait methods), ORG-10 (`row_cascade`), MSG-2 (`remove_for_bot`), MTG-5 (`record_bot_retirements`, `retire`), MEM-8 (`purge_cleared_conversation`). Where one of the last three has not landed, see step 6 |
| Grade | **B** (ends running work, machines and files) |
| Size | 3 procedures that exist, completed; 1 job; about 900 new lines without tests |
| Files you may create or edit | create `bins/api/src/bot_teardown.rs`, `crates/db/src/bot_lifecycle.rs`, `crates/db/src/member_computers.rs`, `bins/worker/src/member_computer_cleanup.rs`, `bins/api/tests/pg_bot_lifecycle.rs`; edit `crates/db/src/row_cascade.rs`, `bins/api/src/store_pg.rs` (`remove_bot` only), `bins/api/src/rpc_bots2/pg.rs` (`set_archived` only) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod bot_lifecycle;` `pub mod member_computers;` · `bins/api/src/lib.rs`: `mod bot_teardown;` · worker `lib.rs`/`main.rs`: register `computer.member-cleanup` |

**CB** = `packages/adapters/src/bots/child-bots.ts`, **C** = `packages/db/src/computers/computers.ts`, **MC** = `packages/adapters/src/computers/member-computers.ts`.

## Scope

What `/rpc/bots/archive`, `/rpc/bots/restore` and `/rpc/bots/remove` do besides their own row; the job `computer.member-cleanup`; the function `bot_teardown::destroy_bot` that deleting a space (ORG-7) and an organization (ORG-21) call for each bot.

Not in it: who may archive or remove (done by T4), `removePreview` (T4), the bot tool that archives a bot (tools area; it calls `bot_lifecycle::archive` with `keep_run`).

## Today in Rust

- `rpc_bots2/pg.rs` `set_archived` changes only `archivedAt`. Runs, routines and the computer go on.
- `store_pg.rs` `remove_bot` deletes threads, member rows, dissolved groups and the bot, and writes the tombstone. The worker's runs, files, pages, the webhook secret, computers and messaging connections stay behind.
- `crates/db/src/run_settlement/cancellation.rs`, `run_stop::stop_runs` from ORG-34, `row_cascade::{delete_worker_rows, end_page_links, delete_groups}` from ORG-10.

## Tables

`bots`, `computers` (`scope` = `team`, `dedicated` or `member`; `scopeKey`; `homeKey`; `memberBotId`; `providerRef`; `state`; `controlHolder`, `controlUserId`, `controlBotId`, `controlLeaseId`, `controlLeaseExpiresAt`), `computer_execution_leases`, `computer_runs`, `routines` (`active`, `nextRunAt`, `resumeOnRestore`), `bot_deletions`, `memory_documents`, `secrets`, the tables of D6. Job: `rakazo_jobs`, task `computer.member-cleanup`.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| B1 | `archive`, in one transaction: all active runs of the bot end `cancelled`, in every conversation; routines that were on get `resumeOnRestore` true, and all routines of the bot, other members' too, `active` false, `nextRunAt` null; the bot's computer leases expire (epoch); control of any screen given through this bot is released, and a teaching recording made under that lease becomes a draft; its dedicated computer, unless `running` or `quarantined`, is marked stopped; `archivedAt` keeps an earlier value, `pinned` false. | CB:329-406 |
| B2 | After the commit: signals `runs` and `routines` of the space; the jobs `run:<id>` and `routine:<id>` go; the bot's screen on the shared computer is released; running member computers of the bot, then its running dedicated computer, are saved and stopped (`state` stopped, machine kept). One that fails does not stop the others. | CB:407-429 |
| B3 | Archiving again repeats B1 and B2: this is how an unfinished archive is completed. | CB:289, 403 |
| B4 | `restore`: the bot's computer must fit the limit of the computer's **owner** (lock and count as ORG-10 A3), then `archivedAt` null; then the caller's own marked routines go on (ORG-10 A4). | `apps/api/src/routines/routine-resume.ts:19-41` |
| B5 | A bot shared as a template: archive, restore and remove send `botTemplates` on `deployment:model`. For `remove` read it before deleting. | `apps/api/src/routes/bots.ts:565, 572, 577-581` |
| D1 | `destroy_bot`, first: messaging connections answered by the bot are removed (MSG-2 I23). | CB:452 |
| D2 | Active runs end in their own transaction; their jobs and those of the bot's routines go. | CB:473-483 |
| D3 | Screen on the shared computer released with `cancel_run_work`; the dedicated machine destroyed. With `strict` a failure to destroy ends the whole removal with an error and no row is deleted; without it the failure is ignored. `bots/remove` is not strict, deleting a space is. | CB:484-490, 447-449 |
| D4 | Then one transaction: bot row `FOR UPDATE`; no row: somebody else removed it, answer `removedGroupIds: []`, `alreadyRemoved: true`. | CB:494-504, 593 |
| D5 | `deleteMemories` false: the bot's memory documents become the space's: `botId` null, `scope` `user`, `path` = `Archived bots/<name with / and \ as "-", "Bot" if empty> (<bot id>)/` + old path. True: they go with the bot. | CB:546-556, 836-839 |
| D6 | Deleted by this package, in this order: artifacts and pages of the bot that belong to no group (with ORG-10 R2 for links); groups with fewer than 2 active bots left (ORG-10 R3); the bot's member rows in the other groups; its computer leases; control of other computers through this bot released; worker rows; the bot row; the webhook secret; its dedicated computer row. The bot row takes with it: threads (own, helper, members' private ones), tasks, runs, steering rows, routines, mails, scratchpad items, skills, imports, member memory, homes, browser profiles, assignments, secrets, grants, external conversations, phone calls, and meeting sessions (so after MTG-5 L32). The database sets `botId` of group artifacts and group pages and all authorship to null. | CB:515-575 |
| D7 | Tombstone in `bot_deletions`: `id` = bot id, name, who, `memoriesPreserved`. | CB:557-565 |
| D8 | Member computers of the bot are *retired* in the same transaction: `scopeKey` = `retired:<computer id>`, `memberBotId` null, and one job `computer.member-cleanup`, key `computer.member-cleanup:<computer id>`, due in 10 minutes. | C:104-136 |
| D9 | After the commit, each independent of the others: meeting sessions retired; screens of runs of dissolved groups released; memory of dissolved groups, of the bot's part in surviving groups and, with `deleteMemories`, of its own chat purged (ORG-10 R5); end of the computer's running time recorded as `deleted`; home of the dedicated computer, the bot's folder and browser profile on the team computer, stored files and share-link tokens removed; D10. | CB:594-673 |
| D10 | A retired member computer: record the end of its time, destroy the machine (already gone counts as done), delete its home, delete the row last. Success deletes the backup job; failure brings the job forward to now. | MC:96-139 |
| D11 | The job does D10 once for `{spaceId, userId, computerId}`; a row that is not `retired:<id>` is left alone and the job ends well. | MC:101-104 |

## Access

As T4: archive and restore for whoever may change the bot, removal for its creator or the space owner. The check is repeated under the row lock in the writing transaction.

## Transactions and order

Groups (by id) `FOR UPDATE` → threads (by id) → bot row → runs → the order of D6. This is the order `remove_bot` has today; keep it, TS takes the bot row first. Nothing that reaches a machine, a disk or a provider happens inside a transaction.

## Build steps

1. `crates/db/src/member_computers.rs`: `retire(tx, MemberComputers::{OfBot(&str), OfMember{space_id,user_id}}) -> Vec<Retired>`, `forget_backup_job(pool, id)`, `retry_now(pool, &Retired)`. ORG-6 uses `OfMember`.
2. `row_cascade.rs`: `delete_bot(tx, bot_id, keep_memories: Option<&str>) -> BotRemains` with the statements of D5 and D6, nothing more.
3. `bot_lifecycle.rs`: `archive(pool, …, keep_run: Option<&str>) -> Archived`, `restore`. With `keep_run` that run and its lease stay.
4. `bot_teardown.rs`: `pub(crate) struct TeardownDeps { pool, supervisor, artifacts, data_dir, keys }`, `destroy_bot(&deps, bot, by_user, DestroyOptions { delete_memories, strict })`, `after_archive`, `delete_retired(&deps, &[Retired])`.
5. `remove_bot` and `set_archived` call these; their answers stay as they are.
6. For a seam that has not landed (messaging, meetings, memory): call nothing, add one line `// Seam: MSG-2 remove_for_bot` at the place, and list it in the report. Do not write a replacement.
7. Worker: handler for `computer.member-cleanup`. The job table knows replace keys; use `ENQUEUE_JOB_SQL`.

## Acceptance tests

1. Archive with runs in the own chat, in a group and in another member's private chat: all cancelled in both tables, jobs gone, the fake supervisor saw screen release and stop. (B1, B2)
2. Archive, then restore: the caller's routine runs again with a wakeup job, another member's does not; control of a screen was released and its recording is a draft. (B1, B4)
3. Archive twice with a failing supervisor the first time: the second call stops the computer. (B3)
4. Remove with rows of every kind that D6 names: none left, a group page and a group file still there without a bot, tombstone there, a second bot complete. (D4, D6, D7)
5. Remove with `deleteMemories` false: documents open under the new path; a name `a/b` gives `a-b`. (D5)
6. Two removals at once: one answers the group ids, one `alreadyRemoved`. (D4)
7. A group of two and a group of three: the first goes with its files, the second stays with two members. (D6)
8. `strict` with a failing machine: error, every row still there; a second try works. Not strict: the bot goes. (D3)
9. Member computer: retired at once, machine destroyed, home gone, job gone. With a failing machine: row and job stay, the worker finishes it. A row that is not retired: untouched. (D8, D10, D11)

## Traps

- `cancel_locked_thread_run` needs the thread lock; a bot's runs are on several threads. Lock all of them, ordered by id, first.
- `chat_group_members.botId` has no cascade and is checked at the commit: a forgotten member row makes the whole removal fail there.
- The triggers on `bots` and `computers` raise `screenGeneration` when a bot is archived or a computer stops. Do not raise it by hand; test 1 checks that it went up.
- The team computer serves other bots: release only this bot's screen, never stop the machine.
- `computer.member-cleanup` must also work for a computer whose space or bot is gone.
- Bot folder names on the team computer come from ids; check the form before you build a path.

## Open points

- Homes of computers on disk: no Rust module deletes `<DATA_DIR>/homes/…` yet. If the computers area has none at build time, add `remove_agent_home(data_dir, home_key)` to `bot_teardown.rs`, with the path rule of `packages/adapters/src/storage/home.ts:392-395` (`resolveAgentHomePath`), and report it.
