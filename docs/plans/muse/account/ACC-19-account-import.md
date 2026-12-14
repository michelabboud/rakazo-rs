# ACC-19 · Reading an account ZIP into new spaces

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-17; ORG-4 (create a space), ORG-7 (delete a space with its content); creating a bot in PostgreSQL; PAG-4 (files); PAG-5 (page check); TOOL-40 (`create_staging`, `commit`); a vetted inflate crate (README, decision 3) |
| Grade | **C** (untrusted archive, a whole account, deletion on failure): acceptance tests 1 to 12 exist before the run; deep review. Two runs: steps 1 to 3, then 4 to 7 |
| Size | 1 HTTP route; about 1,500 new lines without tests |
| Files you may create or edit | create `crates/core/src/zip_read.rs`, `crates/core/src/account_archive.rs`, `crates/db/src/account_import.rs` (with `account_import/{records,messages,files}.rs`), `bins/api/src/account_import_routes.rs`, `bins/api/tests/pg_account_import_acceptance.rs` |
| Shared lines | `crates/core/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `app.rs`: the route without the general body limit |

## Scope

`POST /api/account/import`. It reads archives of this server and of TS (compressed and stored). Not in it: the import page, importing a single agent.

## Today in Rust

Nothing. Types in `crates/contracts/src/account.rs:1225-1345`. `zip_write.rs` of ACC-17 has CRC-32 and the limits for entries and directory.

## Tables

Written: everything ACC-17 lists, in new spaces; also `sidebar_pins`. All ids are new.

## Behaviour

TS: **I** = `apps/api/src/account/account-import.ts`, **Z** = `apps/api/src/account/account-zip-reader.ts`.

**Request**

| Id | Rule | TS |
|---|---|---|
| Q1 | No sign-in 401 `Unauthorized`; content type not `application/zip` or no body 415 `Send the export as application/zip.`; announced or real length over 4 GiB 413 `The export is too large.` Errors as `{"error": text}`. | I:1287-1304 |
| Q2 | Texts of refusals (400 unless said): `The file is not a readable Rakazo export.` (below: *unreadable*), `The export contains an unexpected file.` (*unexpected*), `The export's files are out of order.` (*order*), `The export refers to a missing record.` (*missing*), 413 `The export is too large.` (*too large*). | I:87-91 |
| Q3 | Storage that does not answer: 503 with its text. Anything else: 500 `The import failed.`, details only in the log. | I:1315-1325 |
| Q4 | Success: `{spaces: [{id, name}]}` in the order of the manifest, and the roster signal for the person. | I:484-501, 1311-1314 |

**Archive**

| Id | Rule | TS |
|---|---|---|
| A1 | The body goes into a private file (mode 0600, created new) in the temporary folder, entries are unpacked into a second one and handed on only when size and CRC are right. Both files go away on every path. Nothing of an entry stays whole in memory except manifest, list of executables, one stored file or workspace file, one record line. | I:147-265 |
| A2 | Entries come from the central directory, sorted by the position of their local header. All checks of the cited lines hold: one disk, no encryption, method 0 or 8, ZIP64 values, entry and directory limits, local header equal to the directory, no overlap, descriptor equal. Any miss: *unreadable*. | Z:189-436 |
| A3 | Unpacking stops at the first byte over a limit: manifest 1 MiB, executables 64 MiB, stored file `MAX_UPLOAD_SIZE_MB`, workspace file 8 MiB, all together 16 GiB. Texts: `An artifact in the export exceeds the <size> limit.`, `A workspace file in the export exceeds the <size> limit.`, else *too large*. A record line over 64 Mi characters: *too large*. | I:57-66, 215-232, 460 |
| A4 | Names: the first entry must be `manifest.json`, else *unreadable*. Then only the four forms of ACC-17 R2; no empty, `.`, `..` part, no NUL, no `\` in ids, workspace paths by ACC-17 F3. Else *unexpected*. | I:103-124 |
| A5 | Order: `records.jsonl` of a space opens it; an unknown space is *unexpected*, a second time *order*. Other files belong to the open space after its records, else *order*. A file without a record, a file twice, a second `executables.json`: *unexpected*. | I:410-443 |
| A6 | Manifest: other format *unreadable*; other version `This export is from a newer version of Rakazo.` | I:1214-1229 |

**Spaces and records**

| Id | Rule | TS |
|---|---|---|
| S1 | Each space of the manifest becomes a new space of the person, as if created from the current one: same limit of spaces and name rules, with their texts as 400. A space without records is created empty, after the others. | I:542-561, 488-493 |
| S2 | Any failure removes every space this import created, with files, last one first; a failure of that is logged. Files stored for the open space are removed too. | I:503-527, 1260-1263 |
| S3 | Each line must fit `AccountExportRecord`, else *unreadable*. An id used twice in a space: *unreadable*. Required references must exist, else *missing*; optional ones become null. | I:563-574, 355-377, 617-622 |
| S4 | Bot: made by the normal creation, so that it has chat, computer, browser profile and memory. The avatar family comes from the **old** id. Then the cited fields. Parent bots are linked at the end of the records; `private` is set last of all. | I:1003-1057, 592-602 |
| S5 | Model choice of bots and routines: only what TS carries over. | I:1016, 906; `carriedBotModelPin`, `carriedRoutineModelPin` in `packages/adapters` |
| S6 | Chat: main chats of bots and groups fill the row that exists already, once; helper chats and the person's private chats are new rows. A private chat or private memory of a bot that is not in the archive is left out with all that belongs to it. A chat naming a member's bot and another owner: *unreadable*. | I:661-724, 845-848, 863-864 |
| S7 | Page: unknown icon → null; pinned → also a `sidebar_pins` row at last position + 1024. Versions: the checker's code and abilities, or, when the check fails, the viewer's. `currentVersion` = highest version in the archive; a page without a version: *missing*. | I:733-795, 581-591 |
| S8 | Memory: a document that the creation of the bot already made (same scope, bot, path) is overwritten, else inserted. | I:800-830 |
| S9 | Routine: always off; in the chat only without a watch; filters only for the chat trigger and the watch that came along. | I:877-913 |
| S10 | Skills: `source` `user`, not for all spaces. Board: once; next number = highest + 1. Person of tickets and comments only where the archive says it was the exporter. | I:931-998, 603-607 |
| S11 | Messages are written after all records of the space, 500 at a time: ids inside blocks replaced (a text that is exactly an old id; `(page:<id>)` inside any text); a helper card that was running becomes `failed` with the fixed text; quotes keep an unknown id. Then the chat's next number = highest + 1. All sealed, with search tokens, as a normal message. | I:267-309, 725-732, 1059-1118 |
| S12 | Files: stored sealed, size and SHA-256 from the bytes. Rows at the end of the space; a file whose bytes did not come gets no row, and its versions go with it. | I:1120-1134, 1171-1205 |
| S13 | Workspace files are collected in a private folder that starts as the bot's fresh workspace, marks of `executables.json` only for files of this archive, then saved as one state. | I:1136-1168, 1206-1207 |

## Access

The signed-in person is the owner of everything created. No id, role, owner or person of the archive is used except to find records inside it.

## Transactions and order

Records are many small writes, not one transaction: the import can take long. S2 is what makes it all or nothing. A server that stops in the middle leaves its spaces, as in TS.

## Build steps

1. `zip_read.rs`: A2, A3 over a file; the inflate behind a trait until decision 3 is taken.
2. `account_archive.rs`: A4, A5 as a state machine, id replacement of S11. Pure.
3. Tests of both with written-out archives, also damaged ones for each check of A2.
4. `account_import.rs`: spaces and records. 5. Messages. 6. Files and workspaces. 7. Route and S2.

## Acceptance tests

1. Round trip: ACC-17's archive of a full account gives new spaces whose second export equals the first, apart from ids, times of the import, and routines that are off.
2. An archive made by TS (fixture, compressed) imports. (A2)
3. Failure in the second space: no new space, no file left. Storage down in the middle: 503 and the same. (S2, Q3)
4. Person at their limit of spaces: the limit's text, nothing left. (S1)
5. Entry that unpacks to more than its limit: stops, 400 or 413, no temporary files. (A1, A3)
6. Names with `..`, absolute, `\`, NUL, a file before its records, twice, without a record. (A4, A5)
7. Damaged: CRC, size, overlap, encrypted, second disk, 100,001 entries. (A2)
8. Line that is not JSON, unknown type, id twice, missing bot. (S3)
9. Private bot and private chats: after the import nobody but the person sees them. (S4, S6)
10. Links to pages and files inside messages point to the new ids; a text that only contains an old id stays. (S11)
11. Routine that was on is off; no job exists. (S9)
12. Other member's data untouched; the archive names another person's ids: no effect. (Access)
13. Every sealed column is sealed in the database, and search finds an imported message. (S11)
14. Workspace file with an executable mark. (S13)

## Traps

- `mkdtemp` folders: one for each space; remove them by the path this process made, never by a pattern.
- The general request limit of the router must not apply, and the body must not be collected.

## Open points

- Not ready to run: five of the dependencies are not in main. Put it last.
- Whether a failed import after a server stop should be cleaned up is not decided in TS either.
