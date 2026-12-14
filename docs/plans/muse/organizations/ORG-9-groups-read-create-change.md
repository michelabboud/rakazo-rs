# ORG-9 · Group chats: list, open, create, duplicate, change

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-4 (`spaces::lock_space`), T4 (bots on PostgreSQL), T5 (run settlement), ORG-34 (`run_teardown`, `run_stop`, which `update` uses), ORG-10 (creates `groups.rs`; runs first) |
| Grade | **B** |
| Size | 6 procedures; about 700 new lines without tests |
| Files you may create or edit | create `crates/db/src/groups.rs` (if ORG-10 made it: extend), `bins/api/src/rpc_groups_pg.rs` (same), `bins/api/tests/pg_groups.rs` |
| Shared lines | `bins/api/src/pg_procedures.rs`: `groups/list`, `groups/listArchived`, `groups/get`, `groups/create`, `groups/duplicate`, `groups/update` · `crates/db/src/lib.rs`, `bins/api/src/lib.rs`, `bins/api/src/app.rs`: the lines of ORG-10, if missing |

**G** = `packages/db/src/spaces/groups.ts`, **RB** = `apps/api/src/routes/bots.ts`, **GC** = `packages/contracts/src/spaces/groups.ts`.

## Scope

`/rpc/groups/list`, `listArchived`, `get`, `create`, `duplicate`, `update`.

Not in it: archive, restore, remove (ORG-10); groups inside `spaces/list` (ORG-8, which uses `group_rows` of this package); sending (ORG-13); importing groups (`bots/importGroups`, done by T4); sections (`botSections/*`, handed over).

## Today in Rust

- All nine procedures run in memory: `bins/api/src/rpc_vault2.rs` 1309 to 1686. Contract types exist in `rakazo_contracts::spaces` (`Group`, `GROUP_MEMBER_MIN`, `GROUP_MEMBER_MAX`).
- `store_pg.rs` `space_groups` (3606) and `SPACE_GROUPS_SQL` (617) read groups for `spaces/list`; the preview text comes from `latest_blocks_text` through the function that line 3616 calls. Reuse that function for the preview.
- `store_pg.rs` `send_message` and `resolve_thread_id` accept a group id already. `conversation_scope::group_chat_sql!` joins a group to its thread.
- `thread_messages` (2248 on) builds a message page for a thread.

## Tables

`chat_groups`: `id`, `spaceId`, `userId`, `name`, `pinned` default false, `archivedAt` null, `sectionId` null, `createdAt`, `updatedAt`. `chat_group_members`: `groupId`, `botId` (key of both), `createdAt`. `threads`: `groupId` unique, `botId` null for a group, `spaceId`, `userId`, `nextEventSeq`, `nextMessageSeq`, `historyCompactionGeneration`. Read: `bots` (`name`, `color`, `avatarSet`, `archivedAt`), `runs`, `messages`, `thread_reads`, `bot_sections`. Sealed: message `blocks`, as the existing page reader opens them.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| G1 | `create`: `name` trimmed, 1 to 80 UTF-16 units; `botIds` 2 to 10, all different. Otherwise the generic validation answer. | GC:15-17, 44-54 |
| G2 | Every bot must belong to the actor's space and not be archived, whoever created it; otherwise 404 "Resource not found". Private and shared bots are both allowed. | G:127-135 |
| G3 | Space lock → membership missing: 404; space being deleted: 409 "Space deletion is already in progress"; paused: 403 `SPACE_PAUSED`. | G:409-412; `spaces.ts:271-289` |
| G4 | Written: group (`userId` = actor, name through the readable-name function, which may give an empty name), one thread with `groupId`, members in the order of `botIds`, with `createdAt` one millisecond apart. The order matters: a message without a mention wakes the first member. | G:149-161, 413-432 |
| G5 | Answer of `create`, `duplicate`, `update` and each row of both lists: `id, spaceId, name, pinned, sectionId, archivedAt, members, threadId, preview, unread, snoozedUntil, updatedAt, createdAt`. | G:76-94 |
| G6 | `members`: `botId, name, color, avatarSet, status` ordered by `createdAt`, `botId`. `status`: the bot's active runs in **any** thread whose trigger is not a background one; first `waiting_takeover` or `waiting_input`, else `running`, else `leased`, else the newest; none → `idle`. | G:66-74, 163-179; `packages/db/src/threads/thread-listing.ts:13-37` |
| G7 | `preview` = the first text block of the newest message as plain text, empty for a delivery message or none. `unread`, `snoozedUntil` = the caller's own `thread_reads` row, else false and null. | `thread-listing.ts:94-109`; `thread-reads.ts:17-29` |
| G8 | `list`: groups of the space that are not archived and have at least 2 members that are not archived; archived bots are left out of `members`. Order `pinned` desc, `updatedAt` desc (add `id` as the last key). | G:359-376 |
| G9 | `listArchived`: archived groups, and groups that are not archived but have fewer than 2 active members and at least one archived one. `members` shows archived bots too. Same order. | G:333-356, 190-200 |
| G10 | `get`: a group that G8 would list, else 404 "Resource not found". Adds `messages`: the newest page (100) of the thread, ascending, in the same shape as `threads/messages`. | RB:722-735; G:380-391 |
| G11 | `duplicate`: source as G10. New name: readable source name cut to 75 UTF-16 units + " copy"; an empty name stays empty. Bots: the source's active members in order. Then G2 to G5. Messages, pin and section are not copied. | RB:736-742, 937-940 |
| G12 | `update` input: `groupId`; optional `name`, `botIds` (as G1), `expectedBotIds` (at most 10), `pinned`, `sectionId` (null removes). A given section that does not exist in the space: 404 "Resource not found". | GC:56-65; RB:743-753 |
| G13 | The group is missing, in another space or archived: 404 "Resource not found". | G:455-467 |
| G14 | `expectedBotIds` given and not the same set as the members that are not archived: 404 with the message "Group members changed. Refresh and try again.". | G:469-478 |
| G15 | Without `botIds`, a group with fewer than 2 active members: 404 "Resource not found". | G:479-486 |
| G16 | With `botIds`: the member rows are replaced by the new list (G4 order). Active runs of the removed bots in this conversation are cancelled (ORG-34 `active_conversation_runs` with the bot filter, `cancel_runs`). Archived members that are not in `botIds` leave too. | G:487-525 |
| G17 | `updatedAt` = now on every `update`, also when only `pinned` changes. Fields that were not given stay. | G:526-533 |
| G18 | After the commit the cancelled runs' work is stopped (ORG-34 `stop_runs`). The answer is the new state. | RB:754-757 |

## Access

Every member of the space, guests included, may read and change every group of it. No group belongs to one person. Outsiders, former members and other spaces: 404. The actor's space is the space; no input names one.

## Transactions and order

`create`, `duplicate`: `lock_space` → checks → group → members → thread → read back → commit. The bots are checked **inside** the transaction, with `FOR SHARE` on the `bots` rows, so that a bot archived at the same time is seen.
`update`: group `FOR NO KEY UPDATE` → thread `FOR UPDATE` → checks → cancel runs → name → members → group → read back → commit → `stop_runs`.
Never lock the thread before the group.

## Build steps

1. `crates/db/src/groups.rs`: `pub struct GroupRow {…}`, `pub async fn group_rows(conn, space_ids: &[String], user_id, which: GroupFilter) -> Vec<GroupRow>` with `GroupFilter::{Open, Archived, One(&str)}`: one statement for groups, one for members with their status, so a list makes two queries, not one per group.
2. `create`, `update -> Updated { group, cancelled: Vec<CancelledRun> }`, `lock_group(tx, space_id, group_id, ForDelete)`.
3. `rpc_groups_pg.rs`: handlers. The memory version stays for the mode without a database.
4. Put the section check of G12 in the same transaction (`bot_sections` row `FOR KEY SHARE`).

## Acceptance tests (`bins/api/tests/pg_groups.rs`)

1. Create with three bots in the order C, A, B: exact answer, same order in `list`, `get` and after `restart()`; one thread. (G4, G5, G8, G10)
2. Name of 80 and 81 units, 1, 2, 10 and 11 bots, a bot twice, an archived bot, a bot of another space, a paused space, a space being deleted. (G1 to G3)
3. Status: one member with a queued and a waiting run shows `waiting_input`; a background run does not count. (G6)
4. Two members with different read state see different `unread`. (G7)
5. Archive bots until one is active: the group moves from `list` to `listArchived` with all members, `get` gives 404. (G8 to G10)
6. Duplicate: name cut without splitting an emoji, only active bots, no messages. (G11)
7. Update: rename only, pin only, section set and removed, foreign section, members replaced with a new order, wrong `expectedBotIds`. Fields not named stay. (G12 to G17)
8. Replace a member that has a queued and a running run: both end `cancelled` in `runs` and `rakazo_runs`, the job is gone; the runs of the members that stay go on. (G16, G18)
9. Two updates of the member list at the same time with the same `expectedBotIds`: one works, one gives G14. (G14)
10. Former member, member of another space, signed out: 404, 404, 401 for all six. (Access)

## Traps

- `expectedBotIds` compares with the **active** members only; `removedBotIds` of G16 with all.
- `listArchived` contains groups whose `archivedAt` is null. The client needs that to restore them.
- `chat_group_members` (`groupId`,`botId`) is unique: replace the list by deleting first, then inserting, in one transaction.
- Cutting at 75 counts UTF-16 units; a cut in the middle of a pair drops the half. `slice` in TS would keep it; the stored text must be valid UTF-8, so drop it.

## Open points

None.
