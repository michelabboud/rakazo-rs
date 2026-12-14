# ACC-18 · Export of one bot, and of chosen bots as a ZIP

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-17 (`zip_write`, `export_links`, the workspace trait), conversation access (in main) |
| Grade | **C** (a link that gives out chats and memory): acceptance tests 1 to 6 exist before the run |
| Size | 1 procedure, 2 HTTP routes; about 600 new lines without tests |
| Files you may create or edit | create `crates/core/src/bot_export.rs`, `bins/api/src/bot_export_pg.rs`, `bins/api/tests/pg_bot_export_acceptance.rs` |
| Shared lines | `crates/core/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `app.rs`: `/api/bots/export` · `auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: `GET /api/bots/export`, reason `One-time download link` · `rpc_account_pg.rs` `dispatch` and `pg_procedures.rs`: `export/bot` |

## Scope

`/rpc/export/bot`, `POST /api/bots/export`, `GET /api/bots/export?token=`. Not in it: importing a bot (lane T4).

## Today in Rust

`export/bot` from memory in `bins/api/src/rpc_account.rs`. `ExportManifest` in `crates/contracts/src/account.rs` (1315). Messages of a chat as the page shows them: the page reader of `threads` in `bins/api/src/store_pg.rs` (search `message_page_sql`). `conversation_scope` for who sees which chat and routine. `bins/api/src/http_body.rs` (ACC-13).

## Tables

Read: `bots`, `bot_computers`, `threads`, `messages`, `memory_documents`, `routines`, `spaces` (`pausedAt`, `deletingAt`), `space_members`, `user`. Written: `verification`; a member's private chat row when the bot is private and they have none yet.

## Behaviour

TS: **B** = `apps/api/src/bots/bot-export.ts`.

| Id | Rule | TS |
|---|---|---|
| E1 | `export/bot {botId}`: any member of the space may export a bot of the space that is not archived. Gone, or without chat or computer: not found, as for `bots/get`. | B:59-65; `packages/db/src/bots/bot-repository.ts:567-588` |
| E2 | Answer: `version` 1, `exportedAt`, `bot {name, description, instructions, color, avatarSet}`, `memory [{path, content}]` of the bot in this space, `routines [{name, prompt, crons, timezone}]`, `files`, `history`. | B:103-117 |
| E3 | History: for a private bot the caller's own chat with it (created when missing), else the shared one; all messages, oldest first, read in pages of 500, background and bot-to-bot messages included. | B:101; `apps/api/src/threads/thread-message-pages.ts:147-168` |
| E4 | Routines: those of the bot that this person may see: their own private ones; and of the rows without `memberUserId`: those of a shared bot, their own, and those that run in a group. | B:78-81; `packages/db/src/bots/member-threads.ts:159-168` |
| E5 | Files: none for a private bot. Else the bot's workspace folder without hidden entries at the top. Valid UTF-8 as text, a byte order mark kept; anything else base64 with `encoding: "base64"`. | B:82-100, 121-130 |
| E6 | `POST {botIds}`: no sign-in 401 `{"error":"Unauthorized"}`; content type (before `;`) not `application/json` 415 `Send the bots as application/json.`; body over 67,064 bytes: the usual too-large answer; not 1 to 1,000 ids of 1 to 64 characters: 400 `Invalid request`. Repeated ids count once, order kept. One bot not found: 404 `Not found`. | B:133-136, 166, 241-262 |
| E7 | Then every bot is built once and thrown away. Too large is a bot: with a workspace file over 16 MiB; whose JSON (two spaces of indent) is over 16 MiB; that the import would refuse (E8); or that no longer fits into what is left of 256 MiB, where each one takes its JSON + 128 + twice the length of its name in bytes. Any too large: 422, code `not_exported`, text `Too large to export`, `details.tooLarge` = the names. Other errors end the request. | B:139-155, 182-225 |
| E8 | Accepted by the import: `bot`, `memory`, `routines` are there, at most `AGENT_IMPORT_MAX_FILES` each, all fit their types, and the JSON of only what an import keeps is at most 1,000,000 UTF-16 units. | B:146-155; `packages/core/src/agent-import/rakazo-export.ts:21-44` |
| E9 | Success: a one-time link (ACC-17 L2) with prefix `bots-export-` and the value `{spaceId, userId, botIds}`; answer `{token}`. No identity confirmation here, as in TS. | B:263-266 |
| E10 | `GET`: the link is used up at once. 410 `Export link expired` when: unknown, expired, value not readable, person gone or deactivated, no longer a member, space paused or being deleted, one bot gone. | B:268-286 |
| E11 | Then the bots are built again one by one and streamed. A bot that became too large breaks the download. Limit 256 MiB. Log names `bots.export.failed`, `bots.export.aborted`. File `rakazo-bots-YYYY-MM-DD.zip`. Every answer `no-store`. | B:287-312 |
| E12 | Name of each file: the bot's name in NFC, lower case; runs of `\ / : * ? " < > \|`, control characters and white space become `-`; leading `.` and `-` go; at most 100 bytes, never inside a character; trailing `.` and `-` go; empty: `bot`. When the part before the first dot is a device name (`con prn aux nul com1-9 lpt1-9`) it gets `-bot`. Then `-export.json`; a name already taken gets `-2`, `-3`, … before it. | `packages/core/src/agent-import/rakazo-bot.ts:38-72` |

## Access

Membership at issue and again at download. A private bot gives each member only their own chat, no files and only their routines. The link holds space, person and bots; nothing is taken from the request of the download.

## Transactions and order

None, except creating a missing private chat, with the function of conversation access. At most one bot's export is in memory.

## Build steps

1. `bot_export.rs`: E7's arithmetic, E8, E12, E5's encoding: pure, with tests.
2. `bot_export_pg.rs`: `manifest(actor, bot, limits)`; then procedure and routes.
3. As ACC-17 step 5: without TOOL-40 in main the three stay out of the allow list and the router.

## Acceptance tests

1. Full manifest of a shared bot with sealed chat and memory. (E2 to E5)
2. Private bot, member who did not make it: own chat only, no files, no routines of others. (E3 to E5)
3. POST with two bots, GET: two entries; again: 410. (E9 to E11)
4. Between POST and GET: member removed; space paused; bot archived; account deactivated: 410 each. (E10)
5. Bot of another space in the list: 404, no link. (E6)
6. Name table: `CON`, `.hidden`, `a/b`, 200 times `é`, two bots `Max`, `MAX`, empty after cleaning. (E12)
7. One bot over the limit: 422 with its name; the other is not named. (E7)
8. Binary file, file with byte order mark, file of 17 MiB. (E5, E7)
9. 1,201 messages complete and in order. (E3)

## Traps

- JSON with indent 2: `serde_json::to_vec_pretty` writes empty lists as `[]` like JavaScript; keep key order of E2.
- E8 counts UTF-16 units, E7 bytes.

## Open points

- None.
