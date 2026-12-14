# OPS-11 · Sealing and unsealing all stored content, and the switch `CONTENT_ENCRYPTION`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-2 (its handling of `DATABASE_MIGRATION_URL` is **not** used: this program runs with the server's login). Run it before any package that adds another sealed column |
| Grade | **C**: rewrites every message of every customer. Tests 1–14 exist before the run; deep review |
| Size | 1 program, 3 commands · about 1,300 new lines |
| Files you may create or edit | new `bins/api/src/bin/rakazo_content.rs`, `bins/api/src/content_admin/{mod,args,artifacts}.rs`, `crates/db/src/content_migration/{mod,registry,rewrite,status}.rs` (takes the place of `crates/db/src/content_migration.rs`), `bins/api/tests/pg_content_admin.rs`; edit `crates/auth/src/content_rows.rs` (K1 to K4), `bins/worker/src/main.rs` (remove the one-shot mode), `bins/worker/tests/pg_content_migration.rs` (call the library instead) |
| Shared lines | `bins/api/src/lib.rs`: `pub mod content_admin;` |

## Scope

The program `rakazo_content` with `status`, `migrate`, `decrypt` for database columns and files; the table of all sealed columns; the settings of sealing for both programs.

Not here: vault items, saved keys and arguments of MCP servers, `rotate`, `reencrypt`, `export` (OPS-12); key managers (OPS-13). Their commands exist in the usage text from the start and answer `not available yet`, exit 1, until OPS-12 lands.

## Today in Rust

- `crates/db/src/content_migration.rs`: `migrate_content` (198) for `messages`, `events`, `tasks` only; started by `RAKAZO_CONTENT_MIGRATION` in `bins/worker/src/main.rs:85-108`, which goes away.
- Sealing: `crates/auth/src/content_crypto.rs` `seal_text` (90), `open_text` (115), `seal_json` (168), `open_json` (206), `json_key_ids` (232), `json_needs_sealing` (250), `search_tokens` (406), `is_sealed_artifact` (464), `artifact_key_id` (468), `seal_artifact` (500), `open_artifact` (547).
- Keys: `ContentKeyRing` (`crates/auth/src/content_rows.rs:191`), `crates/db/src/space_keys.rs`. Stored files: `bins/api/src/artifact_storage.rs`.
- `CONTENT_ENCRYPTION` is read nowhere. The API checks its key settings at start (`app.rs` `validate_production_encryption`); the worker does not.

## Tables

`space_keys` and the 16 tables of the registry.

## Behaviour

**G** = `packages/db/src/encryption/content-migration.ts`, **L** = `apps/api/src/cli/content-encryption.ts`, **F** = `packages/adapters/src/storage/artifacts.ts`.

### Settings, API, worker and every operator program alike

| Id | Rule | TS |
|---|---|---|
| K1 | `CONTENT_ENCRYPTION`: trimmed, any case; empty or `on` → new content is sealed; `off` → new content is stored open. Else the program ends with `CONTENT_ENCRYPTION must be "on" or "off".` | `packages/core/src/node/secrets-guard.ts:33-43` |
| K2 | `off` changes writing only. Sealed rows are read as before. The ring gets `encrypts_writes()`; every place that seals asks it. Put the question into `seal_*_for_space`, not into each caller: list the callers with `grep -rn "seal_text\|seal_json\|seal_artifact" bins crates` and name any that does not go through it. | `packages/db/src/encryption/content-keys.ts:350-355` |
| K3 | With a PostgreSQL store, `ENCRYPTION_KEY` and `ENCRYPTION_MASTER_KEYS` must be valid, for the worker as for the API: move `validate_production_encryption` to where both call it. `ContentKeyRing::from_process_env` returns `Result<Option<_>>`; a faulty setting is an error, never "no ring". | new; `content-keys.ts:32-59` |
| K4 | `migrate` seals whatever K1 says. | L:95-102 |

### Registry

| Id | Rule | TS |
|---|---|---|
| G1 | One constant table. Per entry: table, columns, text or JSON, the owner column that goes into the seal, how the space is found, whether `"updatedAt"` is kept, whether search tokens belong to it. | G:14-60 |
| G2 | Text, owner in brackets: `routine_items."itemKey"` ("routineId") · `meeting_sessions."meetingUrl"`, `transcript`, `attendees` ("userId") · `phone_calls."toNumber"`, `"toLabel"`, `goal`, `outcome` ("userId") · `messages."toolHistory"` ("threadId") · `memory_documents.content` ("userId", keep date) · `memory_revisions.content` ("documentId") · `member_memory_documents.content` ("botId", keep date) · `member_memory_revisions.content` ("documentId") · `memory_suggestions.content` ("botId", keep date) · `threads."historyCompactionSummary"` ("userId") · `tasks.prompt` ("threadId", keep date) · `bot_email_messages."fromAddress"`, `"fromName"`, `subject`, `text` ("botId", tokens) | G:50-280 |
| G3 | JSON: `native_calendar_requests.operation`, `result` ("userId") · `page_reader_states."values"` ("userId") · `collection_records."values"` ("collectionId", tokens, keep date) · `phone_calls.facts`, `transcript` ("userId") · `messages.blocks`, `"replyQuotes"` ("threadId", tokens) · `events.payload` ("threadId"). Open **each** entry in G:50-280 and take columns, owner and the query for the space from there; `messages` and `events` get their space through their thread. | G:50-280 |
| G4 | A sealed column of a table that only Rust has gets an entry in the package that makes it. Test 3 fails if a writer seals a column that the registry does not know. | new |

### Rewriting

| Id | Rule | TS |
|---|---|---|
| R1 | Entry after entry; rows by `id`, 200 at a time. A row needs work: to seal, when a column that is not null and not empty is open, or its search tokens are missing; to unseal, when a column is sealed or tokens are there. | G:290-361 |
| R2 | Rows that need work: one transaction per 200, time limit 60 s: lock them `FOR UPDATE` in order of id, **read again**, rewrite. `"updatedAt"` is kept where G1 says so. Tokens are computed from the open text when sealing, emptied as G's `writePlaintext` does when unsealing. | G:362-413 |
| R3 | Unsealing: an open text that itself looks like sealed text gets U+200B in front. | G:388-397 |
| R4 | One value that cannot be opened stops the command with table, column and row id, exit 1, and no content. Earlier batches stay written; running again continues. | G:314-319 |
| R5 | A dry run counts what it would rewrite and writes nothing. Keys are created only by sealing. | L:137-162 |

### Files under `DATA_DIR/artifacts/<space>/<id>`

| Id | Rule | TS |
|---|---|---|
| F1 | No such folder: `artifacts: no artifact directory under DATA_DIR; files were not checked`, go on. | L:138-139; F:245-250 |
| F2 | Not in a dry run: first delete files with `.sealing-` in the name that are older than 10 minutes: `artifacts: removed <n> temporary files left by an interrupted run`. | L:140-143; F:285-296 |
| F3 | Per file: open it; not there → unchanged. Already as wanted → unchanged. Else write `<file>.sealing-<uuid>` (new, mode 0600), sync, check that the open original still has a link, rename over it. Always remove the temporary file. Stream it; files reach the upload limit. | F:328-370 |
| F4 | One file fails: `artifact <space>/<id>: failed`, go on, exit 1 at the end. Last line `artifacts: <n> of <n> rewritten` or `artifacts: not checked in a dry run`. | L:152-162 |

### Commands

| Id | Rule | TS |
|---|---|---|
| C1 | Usage: the text L:36-50 with `rakazo_content` for `content-encryption`. Wrong use: usage on stderr, exit 2: `--reencrypt` only with `rotate`; `--dry-run` not with `export`; `--space`, `--thread`, `--bot`, `--output` only with `export` and never empty. | L:36-91 |
| C2 | `migrate`: with sealing off first `CONTENT_ENCRYPTION is off: new content is still stored in plaintext`; then per entry `<table>: <updated> of <scanned> rewritten` (dry run `to rewrite`), then files, then OPS-12's parts. | L:132-162, 258-264 |
| C3 | `decrypt`: with sealing on first `CONTENT_ENCRYPTION is on: new content and vault saves are still encrypted; set it to off before rolling back`; then as C2. | L:293-299 |
| C4 | `status`, read only: per counted column group `<name>: <plaintext> of <rows> in plaintext` with the queries G:499-561, in their order, in one transaction with `statement_timeout = 0` and at most 60 min; then OPS-12's lines; `space keys under master key <id>: <n>`; `active master key: <id>`; files `artifacts: <open> of <all> in plaintext`, with left-overs `, <n> temporary files from an interrupted run (migrate removes them)`, or `artifacts: no artifact directory under DATA_DIR; run where the data volume is mounted`. | L:228-257; G:492-574 |
| C5 | SIGINT, SIGTERM: end after the running batch, exit 1. Any failure: `content-encryption <command> failed: <message>`, exit 1. | L:104-106, 302 |

## Access

Whoever can start the program on the server. It reads every space as the server itself and prints no content.

## Transactions and order

R2 is the only writing transaction: row locks of one table, nothing else. The services may run: they see a row either open or sealed and read both.

## Build steps

1. K1 to K4. 2. `registry.rs`. 3. `rewrite.rs` with one generic function for text and one for JSON. 4. `status.rs`. 5. Files. 6. Program; remove the worker's mode and say so in the documentation that names it (`grep -rn RAKAZO_CONTENT_MIGRATION docs README.md RUNBOOK.md`).

## Acceptance tests

TS cases: `packages/db/src/encryption/content-encryption{,.postgres}.test.ts`, `packages/adapters/src/storage/artifacts.test.ts`.
1. One row per entry, open → `migrate` → all sealed and equal after reading through the API's own readers → `decrypt` → byte for byte as before, dates included. (R1–R3) 2. The same with rows that a TypeScript server sealed (fixtures with a known key). 3. Every writer that seals is called once; every column that then starts with `rkz1:` or holds `$sealed` is in the registry. (G4) 4. A second `migrate` rewrites 0. 5. A message is edited between reading and locking: the edit stays. (R2) 6. Killed in the middle; run again. 7. Wrong key on one row: names the row, exit 1. (R4) 8. Text that looks sealed. (R3) 9. Empty strings, null, `[]`. 10. `off`: new message open, old one readable. (K2) 11. `on`, `OFF`, ` off `, `no`. (K1) 12. Worker with a faulty master key setting does not start. (K3) 13. Files: open, sealed, deleted while copying, a young and an old temporary file. (F1–F4) 14. 100,000 messages: memory stays flat. 15. `status` on a half finished table. (C4)

## Traps

- `messages` has two kinds of column with one set of tokens: rewrite them in one statement, or a reader finds tokens for the wrong text.
- A stopped `migrate` is normal. Every reader must accept both forms at any time.
- Statement limits of the server's login stop long counts: C4 lifts them for its own transaction only.

## Open points

None.
