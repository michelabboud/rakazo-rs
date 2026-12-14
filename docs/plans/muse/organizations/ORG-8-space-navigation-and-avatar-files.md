# ORG-8 · The list of a person's spaces, and bot pictures as files

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-2 (`organizations::home_organization_id`), ORG-9 (`groups::group_rows`), MSG-26 (`external_conversations::list_for_spaces`) |
| Grade | **B** (one read across several spaces; a file route) |
| Size | 1 procedure, 1 web route; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/space_navigation.rs`, `bins/api/src/rpc_space_navigation_pg.rs`, `bins/api/src/bot_avatar_files.rs`, `bins/api/tests/pg_space_navigation.rs`; edit `bins/api/src/store_pg.rs`: only `list_spaces` (it calls the new code), and remove helpers that then have no caller |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `bins/api/src/app.rs`: mount of the picture route beside the other `/api/v1` routes · `bins/api/src/pg_procedures.rs`: `spaces/list`, if missing |

**RS** = `apps/api/src/routes/spaces.ts`, **BR** = `packages/db/src/bots/bot-repository.ts`, **AF** = `apps/api/src/bots/bot-avatar-file.ts`.

## Scope

`/rpc/spaces/list` with all its fields and the option `avatarFiles`; `GET /api/v1/bot-avatars/{space}/{bot}/{version}`.

Not in it: creating and renaming spaces (ORG-4), the bot list itself (`bots/list`, done), channels' settings (MSG-26), sections' own procedures (`botSections/*`, handed over), what the first bot does when it is due (account area).

## Today in Rust

- `bins/api/src/store_pg.rs`: `list_spaces` (3396) reads memberships with `SPACE_MEMBERSHIPS_SQL` (570), then per space `space_parts` (3561) with one query for bots, `space_groups` (3606) and one query per group for members. `space_from_parts` (3699) builds the answer.
- Wrong or missing today: N1 (lists every membership), N4 (`current.bots` has the short form), N6 (`canRename`, `canDelete` always true, `hasGuests` always false, `botCount` counts only listed bots, `hasContent` only open content), N7 (channels empty), N8 (first bot due whenever the current space shows no bot), N9 (no `avatarFiles`).
- Reuse: `list_bots_sql`, `row_to_bot`, `space_bot_dto`, `list_bots`, `ensure_member_threads`; contract types `SpaceNavigation`, `Space`; `crates/contracts/src/bots_avatar.rs` (`bot_avatar_file_url` 169, `is_bot_avatar_value` 222, `BOT_AVATAR_FILE_PATH` 119).
- `bins/api/src/rpc_bts.rs` 189 routes the procedure. It does not read the input yet.

## Tables

Read only: `space_members`, `member`, `spaces` (`isDefault`, `deletingAt`, `pausedAt`, `createdByUserId`), `bots`, `chat_groups`, `bot_deletions`, `bot_sections`, `threads`, `thread_reads`, `runs`, `messages` (sealed `blocks`), `external_conversations`. `ensure_member_threads` may insert `threads` rows.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| N1 | Listed: the memberships of the caller in their **home organization**, plus every membership where their `member` role in that organization is exactly `guest`. Other organizations the person belongs to are not listed. Order `createdAt` of the membership, then space id. | RS:479-499 |
| N2 | Home organization = the organization of the actor's space; if the person is a guest there, the oldest organization they own. | `packages/db/src/spaces/spaces.ts:226-238` |
| N3 | The actor's space must be among the rows, otherwise 404 "Resource not found". | RS:560-561 |
| N4 | `current`: `id`, `name`, `bots` in the full form of `bots/list`, `groups` in the full form of `groups/list` (with `threadId`, `archivedAt`, `createdAt`), its channels and its sections. | RS:573-584 |
| N5 | `spaces[]`, one for each row, the actor's space included: `id, name, isDefault, hasContent, shared, hasGuests, botCount, canRename, canDelete, bots, groups, externalConversations, botSections`. Bots in the short form with exactly the fields of RS:604-623, `title` always `""`. Groups with exactly `id, spaceId, name, pinned, sectionId, members, preview, unread, snoozedUntil, updatedAt`. | RS:585-641 |
| N6 | `isDefault`: the space is a default space **and** the caller is an owner. `hasContent`: any bot or group, archived or not and whoever made it, or a `bot_deletions` row. `shared`: more than one member. `hasGuests`: a member with organization role `guest`. `botCount`: all bots, archived too. `canRename`: owner and `deletingAt` null. `canDelete`: owner, not a default space, the list has more than one entry, and `deletingAt` null or older than 5 minutes. | RS:521-559, 588-603; `spaces.ts:81` |
| N7 | Channels: the function `list_for_spaces` of MSG-26 with all space ids, split by space. | RS:520, 580-582, 636-638 |
| N8 | `firstBotDue`: no listed space has content, **and** neither the actor's space nor any space the person created and is still a member of has a bot, a group or a `bot_deletions` row. | RS:571; `apps/api/src/account/first-bot.ts:96-113` |
| N9 | Input is absent, null or `{avatarFiles?: boolean}`. With true, the `color` of every bot and every group member, in `current` and in `spaces[]`, that is a valid picture value (`data:image/…`) becomes `/api/v1/bot-avatars/<space>/<bot>/<version>`; `version` = first 32 hex digits of the SHA-256 of the stored text. If no valid address can be built, the stored text stays. | RS:440-470, 643-647; AF:8-20; `packages/contracts/src/spaces/spaces-rpc.ts:28-30` |
| N10 | Spaces with `pausedAt` keep the stored text, because the picture route is closed for them. | RS:448-449, 644-646 |
| N11 | Sections: order `position`, `createdAt`; add `id` as last key. Bots: `pinned` desc, `position`, `createdAt`, `id`. | BR:262-273, 301 |
| N12 | Bot fields follow the viewer: the viewer's own thread for a private bot, its read state, its preview, run states of any thread the viewer may see. Same functions as `bots/list`. | BR:276-329 |
| P1 | Picture route without a signed-in person: 401, no body, `cache-control: no-store`, `www-authenticate: Bearer realm="rakazo"`. | AF:29-34 |
| P2 | 404 without a body, with `cache-control: no-store`: bot not in this space, space paused, caller not a member, stored value is no picture, or the version differs from the stored one. | AF:35-43 |
| P3 | Found: `cache-control: private, no-cache`, `cross-origin-resource-policy: same-origin`, `vary: Cookie, Authorization`, `x-content-type-options: nosniff`, `etag: "<version>"`. | AF:45-52 |
| P4 | A matching `if-none-match` gives 304 with the headers of P3 and no body. The header may hold `*`, a list, and weak tags. | AF:53; `apps/api/src/http/conditional-request.ts:2` |
| P5 | Body: the base64 part after the first comma; `content-type` = the text between `data:` and the first `;`. An archived bot's picture is served too. | AF:55-58 |

## Access

The reads go across spaces, but every query is bound to the ids of N1, which come from the caller's memberships in the same transaction. N8 looks into the person's own spaces and returns only yes or no. The picture route takes the space from the address, not from the session's current space: membership in **that** space is checked in the SQL.

## Transactions and order

One `REPEATABLE READ, READ ONLY` transaction for the whole list; before it, `ensure_member_threads` for all listed spaces (it writes). The key rings of the spaces are loaded before the transaction.

## Build steps

1. `space_navigation.rs`: `memberships(conn, user_id, space_id)`, `facts(conn, ids)` (one statement with the five facts of N6 per space), `sections(conn, ids)`, `person_has_chats(conn, user_id, space_id)`.
2. Bots of all other spaces in one query (`= ANY($1)`), groups through `group_rows` for all ids in one call. The number of queries must not depend on the number of spaces or groups.
3. `rpc_space_navigation_pg.rs`: build the answer; the avatar replacement is a pure function over the finished answer.
4. `bot_avatar_files.rs`: the route. Read the session with the same helper as the other `/api/v1` routes with a session.
5. Remove from `store_pg.rs` what only the old list used. `get_space` still uses `space_parts`; leave it if so.

## Acceptance tests (`bins/api/tests/pg_space_navigation.rs`)

1. A person with two own spaces, a guest space and a second organization they are a member of: three entries in order, the second organization's space missing. (N1, N2)
2. Exact answer for one space with one private bot, one shared bot, a group, a section and a channel: compare all keys of `current` and of the entry. (N4, N5, N7)
3. Flags: owner and plain member; default space; only one space; deletion begun 1 minute and 6 minutes ago. (N6)
4. Content: only an archived bot; only an archived group; only a deleted bot; nothing. `botCount` with an archived bot. (N6)
5. First bot: new person, true; person who made another space with a bot, false; person invited to a space with bots whose own space is empty, with that space listed, false; person whose former space was handed over, true. (N8)
6. `avatarFiles`: picture, color name, another person's bot, group member, paused space. Then fetch the address: same bytes and type. (N9, N10, P3, P5)
7. Picture: signed out, member of another space, former member, paused space, wrong version after a change of the picture, `if-none-match` equal, weak, list, different. (P1 to P4)
8. Ten spaces with five groups each: the count of statements is the same as with two spaces (count with `pg_stat_statements` if present, else with a counting wrapper in the test). (step 2)
9. Two members see their own preview and unread state of the same shared bot. (N12)

## Traps

- `member.role` is compared with exactly `guest` here, the space role with the comma rule of ORG-2.
- `current` and the entry of the same space in `spaces[]` have different forms. Clients use both.
- The hash is over the stored text, not over the picture's bytes.

## Open points

None.
