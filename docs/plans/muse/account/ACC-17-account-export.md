# ACC-17 · Download of a whole account as one ZIP

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1, PAG-4 (reading a stored file), README decision 1. Build step 5 needs the stored homes of computers: TOOL-40 (`HomeStore::export`), and TOOL-41 where homes live in object storage |
| Grade | **C** (a link that stands for a whole account): acceptance tests 1 to 8 exist before the run; deep review |
| Size | 2 procedures, 1 HTTP route, the ZIP writer; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/core/src/zip_write.rs`, `crates/db/src/account_export.rs` (with `account_export/{records,content}.rs` when it passes 1,000 lines), `bins/api/src/export_links.rs`, `bins/api/src/account_export_routes.rs`, `bins/api/tests/pg_account_export_acceptance.rs` |
| Shared lines | `crates/core/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `app.rs`: the route · `auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: `GET /api/account/export`, reason `One-time download link` · `rpc_account_pg.rs` `dispatch` and `pg_procedures.rs`: `export/accountPage`, `export/accountToken` |

## Scope

`/rpc/export/accountPage`, `/rpc/export/accountToken`, `GET /api/account/export?token=`; `zip_write.rs` and `export_links.rs`, which ACC-18 uses.

Not in it: export of chosen bots (ACC-18), import (ACC-19), the web pages for both.

## Today in Rust

- `bins/api/src/rpc_account.rs` answers both procedures from memory. `crates/contracts/src/account.rs:1225-1345`: format constants, paths, manifest, `AccountExportRecord` (1335). Use them; compare the record fields with the `yield` lines named below first and correct the type where a field is missing.
- `AuthStore` (`bins/api/src/auth_routes.rs:1802-1860`): `create_verification`, `find_verification`, `consume_verification` over the table `verification`, already atomic.
- `rakazo_db::content_read` opens sealed text and JSON. `bins/api/src/artifact_storage.rs:129` `read_bytes`.
- Missing: the ZIP writer. No ZIP or deflate crate is in `Cargo.lock`; none is needed here (Z3).

## Tables

Read only, all by `spaceId` and, where the column exists, `userId`: `user`, `space_members`, `spaces`, `bot_sections`, `bots`, `bot_computers`, `chat_groups`, `chat_group_members`, `pages`, `page_versions`, `threads`, `messages`, `artifacts`, `memory_documents`, `memory_revisions`, `member_memory_documents`, `member_memory_revisions`, `routines`, `scratchpad_items`, `agent_skills`, `boards`, `tickets`, `ticket_comments`. Written: `verification`.

Sealed (open them through `content_read`; a value that cannot be opened ends the export): `messages.blocks`, `messages.replyQuotes`, `threads.historyCompactionSummary`, `content` of the four memory tables. `messages.toolHistory` is never read here.

## Behaviour

TS: **T** = `packages/auth/src/account-export-token.ts`, **X** = `apps/api/src/account/account-export.ts`, **R** = `packages/db/src/account/account-export.ts`.

**Link**

| Id | Rule | TS |
|---|---|---|
| L1 | `accountPage` → `{url, importUrl}`: web origin + `/account-data/export` and `/account-data/import`. | `apps/api/src/routes/content.ts:277-280` |
| L2 | `accountToken` → `{token}`. First the identity confirmation, as ACC-4 does it for a new key (same code and text). Token: 32 random bytes, base64url without padding. Row: identifier `account-export-` + token, hashed by `AuthStore` as its other identifiers are; value = user id; valid 60 s. | `content.ts:281-284`; T:4-27 |
| L3 | `GET`: the token is looked up without using it. Unknown, expired, empty, or the account is deactivated: 410 `Export link expired` as plain text. | T:30-37; X:298-305 |
| L4 | Then the source is prepared (R1). Only then the link is used up, atomically, without looking at the time again; another request was faster: the same 410. An error before that leaves the link usable. | T:43-50; X:306-310 |
| L5 | Every answer: `cache-control: no-store`. Success: `content-type: application/zip`, `content-disposition: attachment; filename="rakazo-export-YYYY-MM-DD.zip"` (UTC). | X:283-285, 313-319 |

**What is in it**

| Id | Rule | TS |
|---|---|---|
| R1 | User `{name, email, timezone}`; every space of the person that is not being deleted, by `createdAt`, then id, with the person's role. | R:80-90 |
| R2 | First file `manifest.json` `{format, version, exportedAt, user, spaces: [{id, name, createdAt}]}`. Then for each space in this order: `records.jsonl`, the stored files, the workspace files, `executables.json` only when at least one file is executable. | X:200-276 |
| R3 | One JSON object per line. Order of types and sorting exactly as in the code: sections, bots, groups, pages each followed by its versions, chats each followed by its messages, files each followed by its versions, memory each followed by its revisions, the person's private memory the same way, routines, scratchpad, skills, board, tickets each followed by its comments. Read in pages of 200. | R:147-613 |
| R4 | Bots: only the person's own, archived ones too. A reference to a bot, group or chat that is not in this file becomes null. Members of a group: only own bots. | R:160-216, 166, 205, 258 |
| R5 | Pages, files, routines, scratchpad: only rows with `memberUserId` null. Page versions up to the page's `currentVersion` as read. | R:221, 242, 372-384, 489, 523 |
| R6 | Chats: own rows without `externalConversationId`, that are either without `memberUserId` and belong to an own bot, own group or own helper, or have `memberUserId` = the person and a `memberBotId`. For the second kind `memberBotId` and `memberBotName` are added. | R:260-299 |
| R7 | Messages: fields as listed; `pinnedAt` and `replyQuotes` only when set; quotes that do not fit their type are left out with one log line. | R:300-331, 19-29 |
| R8 | Memory: space memory and memory of own bots. Private memory: `memberUserId` = the person, with the bot's name, revisions only up to the document's. | R:398-486 |
| R9 | Skills: `source = 'user'`. Board, tickets and comments only for an owner of the space; `createdByExporter`, `authoredByExporter` say whether it was this person. | R:538-613 |
| R10 | Times as ISO text with milliseconds and `Z`. Routine filters that cannot be read become `{}`. | R:138, 506-513 |

**Files**

| Id | Rule | TS |
|---|---|---|
| F1 | Stored files: exactly those written in `records.jsonl`, opened. One that cannot be read is left out with the warning `account.export.artifact_unreadable` (file id, space id). Storage that does not answer at all ends the export. | X:219-237 |
| F2 | Workspace files: for each own bot with a computer, its workspace folder, without hidden entries at the top, at most 8 MiB per file (a larger one: warning, left out). | X:238-255 |
| F3 | A path is allowed when it has no empty, `.` or `..` part (split at `/`, and for `.`/`..` also at `\`), no NUL, no drive letter or UNC start. Others: warning, left out. | X:257-263; `apps/api/src/account/account-home-path.ts:4-11` |

**ZIP**

| Id | Rule | TS |
|---|---|---|
| Z1 | Written as a stream, one file after the other; input in parts of at most 1 MiB, records joined to about 64 KiB; the next part is read only when the client has taken the last. | X:57-180, 182-192 |
| Z2 | Limits: 100,000 entries; directory (46 bytes + name each) 16 MiB; one file below 4 GiB − 1; whole archive 4 GiB − 64 MiB. Over a limit, or any error while writing: the connection is broken off, so that the download fails; never a complete-looking file. Log `account.export.failed`; a client that went away: `account.export.aborted` as a warning. | X:54-55, 76-101, 135-157; `account-zip-format.ts:6-7` |
| Z3 | **Differs from TS:** entries are stored (method 0), not compressed. Local header with the flags data descriptor (bit 3) and UTF-8 names (bit 11), zero sizes and CRC; after the data a descriptor with signature, CRC-32, both sizes. Both importers accept it (`account-zip-reader.ts:393-436, 456-474`). | |
| Z4 | From 65,535 entries on: ZIP64 end record and locator before the end record, with the two counts there 0xFFFF. | `account-zip-format.ts:10-38` |

## Access

Issuing: signed in, identity confirmed in this session. Download: the one-time link alone, for 60 s, once. A deactivated account gets nothing. Every statement has the space **and** the person in SQL; nothing of other members except what R6 and R8 name.

## Transactions and order

No transaction over the whole export: each page of rows is its own statement, as in TS. Files are read after the space's records from the list that these produced. No stored file is read while a transaction is open.

## Build steps

1. `zip_write.rs`: CRC-32 (table), `ZipWriter` over a sink, limits. Tests: the bytes of a two-file archive as a fixture checked with `unzip -t` while you write it; 65,535 and 65,536 empty entries.
2. `export_links.rs`: L2 to L4 with a prefix parameter (`account-export-`, `bots-export-`).
3. `account_export.rs`: `prepare(user)`, and for one space a stream of records. Each type of record in its own function.
4. Route, procedures.
5. Workspace files through a trait `WorkspaceFiles { export(home_key, folder, limits) }` in `account_export_routes.rs`. Its implementation calls `HomeStore::export` of TOOL-40; check there that hidden top entries and the size limit of F2 can be asked for. Until TOOL-40 is in main, do not add the two procedures to `pg_procedures.rs` and do not mount the route: an archive without the workspace files would look complete. Say so in the report.

## Acceptance tests

1. `accountToken` without a recent confirmation: refused, no row. With it: token of 43 characters, the row holds no readable token. (L2)
2. Download works once; second time, after 60 s, unknown, empty: 410. (L3, L4)
3. Two downloads at once: one ZIP, one 410. Account deactivated after issuing: 410. (L3, L4)
4. One space with every record type, all sealed columns sealed: the lines equal a written-out fixture in type, order and fields, and contain plain text. (R2 to R10)
5. Two members in one space: nothing of the other member, except the name of their bot in the person's private chat. Member who is not owner: no board. (R4 to R9)
6. File missing in storage: the rest is there, its record too. Storage down: the download breaks. (F1)
7. A space being deleted is not in it; a space of another person is not in it. (R1)
8. The result read with Node's importer reader (`parseZipArchive`) when the coordinator runs the comparison; in Rust: `unzip -t` of a fixture. (Z3)
9. 201 messages, 201 pages, 201 revisions: complete, in order, none twice. (R3)
10. Workspace: hidden top folder, 9 MiB file, name with `\`, executable file. (F2, F3)
11. Client stops after 64 KiB: reading stops, one warning. (Z1, Z2)

## Traps

- The database compares text ids in pages with `id > cursor`: order and comparison must use the same collation; both stay in SQL.
- HTTP status 200 is sent before the data. An error later can only break the connection; do not catch it and end the ZIP.
- `create_verification` in Rust replaces an existing row with the same identifier; harmless, the identifier is random.

## Open points

- Z3 makes archives larger than TS's. With the deflate crate of README decision 3 the writer can compress later without a change for readers.
