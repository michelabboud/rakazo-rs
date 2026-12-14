# ACC-26 · The first load of the app (`bootstrap`)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 (mount), ACC-3 (`me`), ORG-8 (navigation, picture addresses), ORG-9 (groups), ORG-31 (chat snapshot), MEM-18 (list of routines) |
| Grade | **B** (one read over several spaces, every app start waits for it) |
| Size | 1 procedure; about 350 new lines without tests |
| Files you may create or edit | create `bins/api/src/rpc_bootstrap_pg.rs`, `crates/db/src/other_space.rs`, `bins/api/tests/pg_bootstrap.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod rpc_bootstrap_pg;` · `crates/db/src/lib.rs`: `pub mod other_space;` · `rpc_account_pg.rs` `dispatch`: `"bootstrap"` · `bins/api/src/pg_procedures.rs`: `bootstrap` · in the modules of B2 to B6: `pub(crate)` on the function that builds the answer |

## Scope

`/rpc/bootstrap`: what the app shows first, in one answer.

Not in it: building any of its parts. Each part is the answer of a procedure that exists; this package calls the same function and never writes a second version.

## Today in Rust

In memory: `bins/api/src/rpc_account.rs` `bootstrap` (1966-2070), reached at 2135. It leaves groups, sections and routines empty and knows no run state. It stays for the memory mode. Contract: `AppBootstrap` and `BootstrapInput` in `crates/contracts/src/account.rs` (812, 1682). Reuse both; the parts with type `Value` take the serialized answers.

## Tables

Own reads, only for O1 and O2: `bots` (`id`, `userId`, `spaceId`, `archivedAt`), `chat_groups` (`id`, `spaceId`, `archivedAt`), `chat_group_members` (`groupId`, `botId`), `spaces` (`deletingAt`), `space_members`. Nothing is written here; the parts may create missing `threads` rows, as they do when called alone.

## Behaviour

TS: **B** = `apps/api/src/routes/spaces.ts`, **W** = `apps/api/src/bots/bot-space.ts`.

| Id | Rule | TS |
|---|---|---|
| I1 | Input `{botId?, groupId?}`, both ids. Absent or null input = `{}`. A bad id: the usual answer for bad input. | `packages/contracts/src/account/account-rpc.ts:114-116` |
| I2 | A paused space: refused with the shared answer `SPACE_PAUSED`, 403, before any read. Only `spaces/list` is open there. | `apps/api/src/routes/context.ts:695-704` |
| B1 | Keys of the answer, always there: `me`, `bots`, `groups`, `botSections`, `archivedBots`, `archivedGroups`, `thread`, `routines`, `spaces`, `firstBotDue`. `botSpaceId` and `groupSpaceId` only when O1 or O2 finds one; never null. | B:401-423; `packages/contracts/src/account/me.ts:82-99` |
| B2 | `me`: exactly the answer of `me` (ACC-3). | B:356 |
| B3 | `bots`, `groups`, `botSections` = `current` of `spaces/list`, `spaces` and `firstBotDue` = its fields of the same name, all called with `avatarFiles: true` (ORG-8 N1 to N12). | B:357, 361, 419-420 |
| B4 | `archivedBots` = answer of `bots/listArchived`, `archivedGroups` = of `groups/listArchived`, for the actor's space. The `color` of the bots and of the group members is replaced by the file address as in ORG-8 N9. | B:358-359, 402-416 |
| B5 | The *active bot*: the bot of `botId` when it is in `bots`; else the first of `bots`. A bot that is archived, unknown or in another space gives the first one, without an error. | B:362, 371 |
| B6 | `thread` = answer of `threads/get` for the active bot, whole (ORG-31). `routines` = answer of `routines/list` for it (MEM-18). No bot: `null` and `[]`. | B:388-398 |
| B7 | `groupId` does not change `thread`. The app loads a group's chat by itself. | B:367-371 |
| B8 | The requested bot goes away between the list and B6: answer for the next active bot as if it had never been in the list, at most one repeat; then `null` and `[]`. Any other error of a part is the error of the call; nothing is left out in silence. | B:340-355, 379-387 |
| O1 | Only when `botId` is given and not in `bots`: the space of this bot, if it is a bot **of the caller**, not archived, not in the actor's space, its space is not being deleted, and the caller is a member there, in whichever organization. | B:363-366; W:8-27 |
| O2 | Only when `groupId` is given and not in `groups`: the space of this group under the same conditions, but whoever made the group, and with at least `GROUP_MEMBER_MIN` (2) bots that are not archived. | B:367-370; W:33-57 |

## Access

Any member, guests too. Every part applies its own rules: what the person may not see in the single procedure is missing here too. O1 and O2 answer an id of a space only for something the person could open there; for everything else the key is absent, the same as for an id that does not exist.

## Transactions and order

No common transaction; TS has none. The parts run side by side: `tokio::try_join!` of `me`, navigation, archived bots and archived groups; then O1, O2 and B6. The pool has 4 connections in production, so at most three parts at the same time, and no part may hold a connection while it waits for another one. The navigation and the snapshot each use their own read transaction (ORG-8, ORG-31).

TS begins the chat of a named bot before it knows the list, to save time. Leave that out at first. Measure with test 8; if the call takes more than twice the slowest part, add it, with B5 checked afterwards.

## Build steps

1. `other_space.rs`: `pub async fn of_bot(conn, user, current_space, bot) -> Result<Option<String>>`, `of_group(…)`, one statement each, in the system context (they cross spaces) with the user id in SQL. Check: the cases of test 5 and 6.
2. Find the function behind each procedure of B2 to B6 in main. Take its name there, not from the plans. If a handler builds its answer inline, move that part into a function in the same file and call it from both.
3. `rpc_bootstrap_pg.rs`: `pub(crate) async fn bootstrap(state, ctx, input) -> Result<AppBootstrap, RpcError>`. `choose_active(bots, requested) -> Option<usize>` is pure.
4. The dispatch line and `pg_procedures.rs`. In memory mode nothing changes.

## Acceptance tests (`bins/api/tests/pg_bootstrap.rs`)

1. A person with two bots, a group, a section, an archived bot and an archived group, a routine, a running reply, a second space: every key is equal to the answer of the single procedure called right after it (B2 to B6), the picture addresses included. After a restart the same.
2. `botId` of the second bot: its chat and its routines. Archived, unknown and no id: those of the first bot. (B5)
3. A new person without a bot: `thread` null, `routines` [], `firstBotDue` true, no `botSpaceId` key in the JSON. (B1, B6)
4. A member who sees a shared bot and their own private chat: only their chat. A guest: only what `bots/list` gives them. (Access)
5. `botId` in the other space: own bot → its id; bot of a colleague there, archived bot, space being deleted, former membership, another person's space → no key. (O1)
6. `groupId` in the other space: group of a colleague → its id; one active bot left, archived group, no membership → no key. (O2)
7. `groupId` in this space: no key, and `thread` is still the bot's. (B7)
8. Ten spaces, 50 bots, 100 messages: the number of statements is the same as with two spaces; write the time of the call and of its slowest part into the report. Twenty calls at once finish with a pool of 4.
9. Signed out 401; paused space 403 `SPACE_PAUSED`; input `[]` and a number as `botId` refused. (I1, I2)
10. The bot is archived between the list and its chat (a pause in the test at that point): the answer is the one of the next bot, not an error. (B8)
11. Reading a message's sealed text fails in the snapshot: the call fails like `threads/get`; it does not answer without a chat. (B8)
12. Every stored picture: no `data:` text anywhere in the answer. The address of an archived bot's picture can be fetched. (B4)

## Traps

- `bots` has the full form, `spaces[].bots` the short one (ORG-8 N4, N5). Do not fill one from the other.
- `thread` is the serialized snapshot or `null`, never a missing key: the apps test for it.
- O1 and O2 are not in the memory version in this form. Owner, membership and state of the space all belong into the SQL, not into a check afterwards.
- B4 covers the archived lists, which ORG-8 does not touch. Use its function for the address; do not compute the hash again.

## Open points

- B8's repeat is a decision: TS answers 404 in that moment, and the app would stay empty until it is opened again.
- `AppBootstrap` in Rust has a default for `first_bot_due`. Always send the key.
