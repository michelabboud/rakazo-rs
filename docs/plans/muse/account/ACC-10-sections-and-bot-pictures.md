# ACC-10 · Sections of the bot list, the picture bot

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 |
| Grade | **A** |
| Size | 6 procedures; about 450 new lines without tests |
| Files you may create or edit | create `crates/db/src/bot_sections.rs`, `bins/api/src/rpc_bot_sections_pg.rs`, `bins/api/tests/pg_bot_sections_acceptance.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod bot_sections;` · `bins/api/src/lib.rs`: `mod rpc_bot_sections_pg;` · `rpc_account_pg.rs` `dispatch`: the six procedures · `pg_procedures.rs`: the six |

## Scope

`/rpc/botSections/list`, `create`, `update`, `remove`; `/rpc/botAvatars/generation`, `/rpc/botAvatars/createDesigner`.

Not in it: moving a bot or group into a section (`bots/update`, `groups/update`), the sections inside `bootstrap` and `spaces/*` (`store_pg.rs:651` reads them already), the picture files and their addresses (ORG-8), making a picture (tools).

## Today in Rust

- In memory: `bins/api/src/rpc_misc2.rs` 1600-1752 (create, update, remove), `rpc_registry_fill.rs:1356` (list), `rpc_misc2.rs` for `botAvatars`.
- Contract: `BotSection` in `crates/contracts/src/spaces.rs`. Reuse.
- `bins/api/src/store_pg.rs:1422` `create_bot`.
- The memory answer for a taken name has another text than S4. S4 is right.

## Tables

`bot_sections`: `id`, `spaceId`, `userId`, `name`, `position` int, `createdAt`, `updatedAt`; unique (`spaceId`,`userId`,`name`). `bots.sectionId`, `chat_groups.sectionId` null allowed; their foreign keys set them to null when the section goes. `spaces`: `pausedAt`, `deletingAt`. `space_members`.

## Behaviour

TS: **B** = `packages/db/src/bots/bot-repository.ts`.

| Id | Rule | TS |
|---|---|---|
| S1 | `list`: all sections of the space of the session, whoever made them, by `position`, then `createdAt`, then `id`. Fields `id`, `name`, `position`, `createdAt`, `updatedAt`; not the space. | B:258-274, 427-431 |
| S2 | `create {name, botId?, groupId?}`: `name` trimmed, 1 to 60. Both ids given: validation answer `Provide at most one of botId or groupId`, path `botId`. | `packages/contracts/src/bots/bots-rpc.ts:174-194`; `packages/contracts/src/bots/bot.ts:130-131` |
| S3 | A given bot or group must be in this space and not archived, else 404. | B:441-460 |
| S4 | A section with exactly this name (case counts) exists in the space, whoever made it: with a bot or group that section is used and answered; without one 409 `CONFLICT` `Section name already used`. With several of that name: lowest position, then oldest. | B:462-471; `packages/db/src/database/scope.ts:15-17` |
| S5 | New section: `position` = highest of the space + 1, or 0; owner is the caller. | B:472-485 |
| S6 | Then the bot's or group's `sectionId` is set, in the same transaction. | B:486-493 |
| S7 | `update {sectionId, name}`: unknown in this space 404; same name: the row as it is, `updatedAt` unchanged; name taken by another one: S4's 409. | B:504-533 |
| S8 | `remove {sectionId}`: 404 when unknown. Answer `{id, releasedBots, releasedGroups}`: the numbers count archived ones too. The bots and groups stay, without a section. | B:535-553 |
| A1 | `createDesigner`: creates a bot `Avatar designer`, no description, no instructions, `notifyOnFinish` true, and answers it as `bots/create` does. No greeting run. The same refusals as `bots/create`, among them the owner's rule on who creates bots. | `apps/api/src/routes/bot-avatars.ts:20-28` |
| A2 | `generation`: `{available}`: whether the person has a source for pictures, own or hosted within the server's allowance. Until the models plan delivers it: `trait PictureSource { async fn available(&self, actor) -> bool }`, default false. | `apps/api/src/routes/bot-avatars.ts:17-19`; `packages/adapters/src/media/media-usage.ts:126-133` |

## Access

Sections: every member of the space reads and changes all of them; there is no owner rule. Ids of other spaces are unknown.

## Transactions and order

- Create: target check, then the lock of the space: `pg_advisory_xact_lock(hashtextextended(<spaceId>, 0))` as text exactly so (TS takes the same lock), then membership, then refusal when the space is being deleted or paused with the errors other writes of this space give (`packages/db/src/spaces/spaces.ts:271-289`), then the name.
- Update: the row first; only when the name differs the lock, then the name check, then the write.
- Remove: the row `FOR UPDATE`, count bots, count groups, delete the row. The foreign keys `bots_sectionId_fkey` and `chat_groups_sectionId_fkey` empty `sectionId` of both; write no statement for it. The row lock holds back anyone who moves a bot into the section until the commit. A move that waited then finds no section: the foreign key refuses it, and the caller answers 404.

## Build steps

1. `bot_sections.rs`: `list`, `create`, `rename`, `remove`.
2. `rpc_bot_sections_pg.rs`: handlers; in memory mode nothing changes.

## Acceptance tests

1. Create, list after a restart, rename, remove with one bot, one archived bot and one group in it: `releasedBots` 2, `releasedGroups` 1, all three rows have no section. (S1, S5, S8)
2. Second member creates the same name: 409 with the text; the same with a bot: the first member's section, the bot is in it. (S4, S6)
3. Two creates of one name at the same moment without a target: one 200, one 409, one row. (S4)
4. `Work` and `work` are two sections; 61 characters refused; both ids refused; archived bot 404. (S2-S4)
5. Section id of another space in update and remove: 404, unchanged. (S7, S8)
6. Rename to the same name: `updatedAt` unchanged. (S7)
7. Space being deleted: create and rename are refused. (Transactions)
8. Designer: a bot with these values and a chat, no run. A member who may not create bots is refused. (A1)

## Traps

- The unique key includes `userId`, so the database does not stop two members from using one name. Only the lock does.
- The unique key can still refuse an insert (same person, same name) when a writer outside this package skipped the lock. Map it to S4's 409.

## Open points

- None.
