# MEM-3 · Memory documents, suggestions, budget and export

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (space signal) |
| Grade | **B** |
| Size | 7 procedures, the memory repository and its text functions; about 1,500 new lines without tests |
| Files you may create or edit | create `crates/core/src/memory/mod.rs`, `crates/core/src/memory/expiry.rs`, `crates/core/src/memory/prompt.rs`, `crates/core/src/memory/entries.rs`, `crates/db/src/memory_documents.rs`, `crates/db/src/memory_suggestions.rs`, `bins/api/src/rpc_memory_pg.rs`, `bins/api/tests/pg_memory_acceptance.rs`; edit `bins/api/src/app.rs` (only the mount of the memory router) |
| Shared lines | `crates/core/src/lib.rs`: `pub mod memory;` · `crates/db/src/lib.rs`: `pub mod memory_documents;` `pub mod memory_suggestions;` · `bins/api/src/lib.rs`: `mod rpc_memory_pg;` · `bins/api/src/pg_procedures.rs`: the seven names below |

## Scope

`memory/list`, `budget`, `update`, `remove`, `suggestions`, `reviewSuggestion`, `exportMarkdown`. The repository that runs and bot tools use too (read, commit, remove, create suggestion), and the pure text functions for the prompt block, entry dates and adding one entry.

Not in it: the five provider procedures (MEM-7), the bot tools `remember` and others with replace and remove of entries (MEM-14 extends `entries.rs`), putting memory into a run (MEM-9).

## Today in Rust

- `bins/api/src/rpc_memory2.rs` answers all seven from `Memory2Store`. Copy the text parts that agree with TS: `escape_prompt_data` (189), `truncate_utf8` (198), `PREAMBLE`, `CLOSING`, `scope_label`, `scope_rank`, `memory_usage`, `leave_out`, `build_budget` (775-900). Handlers: list 904, budget 949, update 990, remove 1027, suggestions 1055, review 1090, export 1183.
- `build_budget` does not remove ended entries. B12 needs it.
- `crates/memory/src/postgres.rs` `PostgresMemoryStore` is connected to nothing, stores plain text, creates its own tables and refuses large contents in `commit`. **Do not connect or extend it.** Read its `assert_can_change_locked_bot` (326) for the role rule, then write the new repository.
- `rakazo_memory::bot_memory_max_bytes()` reads `RAKAZO_BOT_MEMORY_MAX_KB` (default 4 KB). `rakazo-memory` is not a dependency of the worker and must not become one here: move the pure function to `crates/core/src/memory/mod.rs` as `bot_memory_max_bytes_from(raw: Option<&str>) -> usize`, same rule; the callers read the variable.
- Sealing: `rakazo_auth::content_crypto::{seal_text, ContentLocation}`, `rakazo_db::content_read::open_text`, `rakazo_db::space_keys::{ensure_current_key, SharedKeyRing}`.
- Time zones: `rakazo_db::routines::checked_zone_offset_seconds`.

## Tables

- `memory_documents`: `id, spaceId, userId, botId?, scope ("bot"|"user"), path, content, revision, createdAt, updatedAt`; unique `(spaceId, scope, botId, path)`. With `botId` null the index does not stop duplicates.
- `memory_revisions`: `id, documentId, revision, content, sourceRunId?, sourceThreadId?, createdAt`; unique `(documentId, revision)`.
- `member_memory_documents`: `id, spaceId, botId, memberUserId, path, content, revision, createdAt, updatedAt`; unique `(spaceId, botId, memberUserId, path)`.
- `member_memory_revisions`: like `memory_revisions`, without the unique key.
- `memory_suggestions`: `id, spaceId, botId, proposerUserId, sourceRunId?, sourceThreadId?, content, status ("pending"|"approved"|"rejected"), reviewerUserId?, reviewedAt?, createdAt, updatedAt`.

`content` of all five is **sealed**: column `content`, row id = the row's id, and as owner: `memory_documents` → `userId` **of the row**; `memory_revisions` and `member_memory_revisions` → `documentId`; `member_memory_documents` and `memory_suggestions` → `botId` (`packages/db/src/encryption/content-keys.ts:195-212`, `content-encryption.ts:124-154`). `memory_documents.userId` is the member who created the document. A later editor seals with the stored `userId`, not with their own.

## Behaviour

M = `packages/memory/src/index.ts`, R = `apps/api/src/routes/memory.ts`, S = `packages/db/src/bots/memory-suggestions.ts`, A = `packages/adapters/src/memory/`, K = `packages/contracts/src/bots/bot-memory.ts`, all in `/home/michel/projects/rakazo`.

| Id | Rule | TS |
|---|---|---|
| B1 | `list` without `scope` or with `bot`/`user`: all documents of the space, filtered by the given `botId` and `scope`. No member documents, no bot check: an unknown bot gives `[]`. TS has no order; Rust orders by `updatedAt` desc, `path` asc. | R 139-155 |
| B2 | `list` with scope `member`: no `botId` → 400 "Private memory needs its bot". Bot not in the space or archived → the isolation 404. Bot not private → `[]`. Otherwise the caller's documents with that bot, `updatedAt` desc, then `path` asc. | R 71-97, 136-138; M 35-56 |
| B3 | When B2 finds no `MEMORY.md` it first creates one with empty content, revision 1. Two requests at once create one. | R 76-86 |
| B4 | Each answer: `id, scope, botId, path, content, revision, updatedAt` with the opened content. | R 87-95, 146-154 |
| B5 | `update` and `remove` find the document by id in the space; if none, the caller's own member document; else the isolation 404. Another member's private document is never found. | R 103-120 |
| B6 | Document of scope `bot` on a private bot: only the bot's creator or a space owner; others 403 "Only this bot's creator or a Space owner can edit its memory." Shared (`user`) documents and those of bots that are not private: every member. | R 121-130 |
| B7 | `update`: any content, also empty, no size limit. If `expectedRevision` is given and differs from the live one (0 when the document is gone): 409 "Shared memory changed since it was read. Read the latest version and save again." Without it the last writer wins. | R 176-196; M 96-99; `packages/adapter-kit/src/memory.ts:36-37` |
| B8 | A commit raises `revision` by one, replaces `content` and adds a revision row with the new content and the optional run and thread ids. The same content is still a new revision. A new document starts with revision 1 and its revision row. | M 100-123 |
| B9 | `update` answers with the new revision and the time of the change. | R 197-206 |
| B10 | `remove`: path `MEMORY.md` → 400 "MEMORY.md cannot be deleted; edit its content instead." Every other document, also the archive `ARCHIVE.md`, goes with all its revisions; the answer is `{ok: true}`, also if somebody removed it in between. | K 58-63; R 209-230; M 170-204 |
| B11 | `budget`: bot in the space, unarchived, else the isolation 404. Documents: the caller's member documents when the bot is private, the bot's documents, and the shared documents of the space. | R 157-175; A `memory-context.ts:82-110` |
| B12 | Before counting, the documents with path `ARCHIVE.md` are left out and, in the others, every line whose stamp has an end date before D is removed. D = today in the zone UTC-12, `YYYY-MM-DD`. Budget never writes. | A `memory-context.ts:112-126`, `memory-expiry.ts:25-27, 70-78` |
| B13 | Stamp: a line, right-trimmed, that ends in `(saved YYYY-MM-DD)` or `(saved YYYY-MM-DD, ends X)`. The line has an end date only if X is a real calendar date (`2026-02-30` is none). `ends when the trip is over` never ends by date. When at least one line is removed, `\r\n` becomes `\n`; otherwise the content stays byte for byte. | A `memory-expiry.ts:6, 58-78` |
| B14 | The block's limit: max(32,768, 4 × bot memory limit) bytes. Order: scope member, bot, user; `MEMORY.md` first in its scope; `updatedAt` desc; revision desc; path; content. | A `memory-context.prompt.ts:10-12, 147-175` |
| B15 | Each document has the heading `## <label>: <escaped path> (revision N<usage>)\n`, with `\n\n` before it from the second on. Only `MEMORY.md` has a usage part, which counts the bytes of the unescaped content. | same, 42-51, 86-90 |
| B16 | A heading that does not fit: this document and all after it are `omitted`. A content that does not fit is cut at a character boundary, keeping the **end** for scope `bot` and the start for the others, is marked `truncated`, and all after it are omitted. | same, 91-123 |
| B17 | Sizes are bytes of the escaped text. `usedBytes` includes preamble and closing. No documents: used 0, both lists empty. | same, 62-82, 124-137 |
| B18 | `suggestions`: the bot must be in the space, archived allowed, else the isolation 404. `canReview` = bot creator or space owner. Reviewers see all pending ones, others only their own. Order `createdAt`, `id` ascending. `mine` = the caller proposed it. | S 75-97; R 231-247 |
| B19 | `reviewSuggestion`: unknown, other space or not a reviewer: the isolation 404. Not pending any more: 409 "This suggestion was already reviewed." The answer to the second of two reviewers is the same 409. | S 100-126; A `memory-suggestions.ts:15-19, 33-42` |
| B20 | `reject` sets status, reviewer, `reviewedAt`. An edited content is ignored. | A same file 43-44; S 128-142 |
| B21 | `approve`: content = the edited one, else the stored one, trimmed. It is stamped (B22) and added to the **bot's** `MEMORY.md` (created when missing). Then the suggestion is settled; an edited content replaces the stored one only if it differs. All in one transaction. | same 34-53, 57-100 |
| B22 | The stamp is ` (saved D)` with D = today in the reviewer's time zone, UTC when none or unusable. A stamp already at the end of the text is replaced. | A `memory-expiry.ts:9-19, 30-50` |
| B23 | Adding: text trimmed. Memory stays as it is, with no new revision, when it already holds the text as complete lines, or when the text is one line and some line is equal apart from the saved date. Otherwise `existing`, a newline if it does not end in one, the text, a newline. | A `memory-tools.ts:39-53`, `memory-expiry.ts:53-56`, `memory-suggestions.ts:83` |
| B24 | If the result is over the bot memory limit and larger than before: 409 "This bot's memory is full. Make room, then approve." and the suggestion stays pending. | A `memory-suggestions.ts:79-81`, `memory-tools.ts:85-92` |
| B25 | Approving on a private bot needs the same right as B6; B19 already guarantees it, the commit checks again under the lock. | M 86-87 |
| B26 | `reviewSuggestion` signals `memory` for the space after the commit. `update`, `remove` and `list` signal nothing. | R 255 |
| B27 | `exportMarkdown`: every document of the space, or of one bot, as `# <path>\n\n<content>`, joined by `\n\n`. No member documents. Order as B1. Nothing found: an empty string. | R 258-266 |
| B28 | `create_suggestion(space, bot, proposer, content, run, thread)`, used by MEM-14: under the lock `memory-suggestion:<botId>:<userId>` it looks at the proposer's pending suggestions for this bot. Equal trimmed content: returns "duplicate". Ten pending: "too many". Else inserts. | S 28, 35-69 |

Input limits: `content` of a review is trimmed, 1 to 1,000 characters (K 66); `decision` is `approve` or `reject` (K 86-91).

## Access

Signed-in member of the actor's space, through `Tenant::begin`. Space owner means the role rule of `space_owner_role_sql!`. B5, B6, B18, B19 are the rest. The scope of a document comes from its row, never from the client.

## Transactions and order

- Commit: `ensure_current_key` before the transaction → `Tenant::begin` → for a manual edit of scope `bot`: bot row `FOR UPDATE`, check B6 → `pg_advisory_xact_lock(hashtextextended('memory-document:' || spaceId || ':' || scope || ':' || coalesce(botId,'') || ':' || coalesce(memberUserId,'') || ':' || path, 0))` → read the row `FOR UPDATE` → compare the revision → write the document → write the revision row → commit. This replaces TS's serializable transaction with three tries (`packages/db/src/database/transaction-retry.ts:48-58`); the lock makes the answer exact without tries, and it is the only guard for documents with `botId` null (see Tables). On SQLSTATE 40001 or 40P01 run again, at most three times in all.
- The repository has `commit(&self, …)` and `commit_in(&mut Transaction, …)`. Approving uses `commit_in`: suggestion row `FOR UPDATE` with `status = 'pending'` → bot lock → document lock → write → settle → commit.
- `remove`: delete the document; its revisions go with it (foreign key).
- Reading many documents: fetch rows and keys on one connection, open them after it.

## Build steps

1. `crates/core/src/memory/`: `expiry.rs` (`stamp_memory_entry(content, today, until)`, `without_stamp`, `without_saved_date`, `split_ended_entries`), `entries.rs` (`append_memory_fact`, `add_entry(existing, fact, max_bytes)`), `prompt.rs` (`build_agent_memory_prompt(docs, max_bytes, bot_limit, hide) -> {text, plan}`, the constants, `escape_prompt_data`, `unescape_prompt_data`, `truncate_utf8`). No input or output, unit tests beside them. `stamp_memory_entry` follows A `memory-expiry.ts:30-44` in full, including `until`.
2. `crates/db/src/memory_documents.rs`: `MemoryScope`, `MemoryDocuments { pool, keys }` with `read(space, scope, bot, member, path)`, `list`, `find_editable`, `commit`, `commit_in`, `remove`, `zone_date(user, now)`.
3. `crates/db/src/memory_suggestions.rs`: `create`, `list`, `review`.
4. `bins/api/src/rpc_memory_pg.rs`: the seven procedures; `app.rs` mounts it for `BtsStore::Postgres`; the provider procedures stay with the old router until MEM-7.

## Acceptance tests

`bins/api/tests/pg_memory_acceptance.rs`; text functions as unit tests.

1. A document committed through the repository is sealed in all its columns, opened by `list`, and survives `restart()`. A second member updates a shared document: the row still opens. (Tables, B4, B8)
2. `list`: every filter; member scope without bot, with an unknown, archived, shared and private bot; ten requests at once create one `MEMORY.md`. (B1-B3)
3. `update` with the right, a stale and no revision; revision rows 1 to 3 with their contents; two updates at once with the same expected revision: one wins, one gets B7's 409. (B7-B9)
4. `update` and `remove` on a private bot's memory by creator, owner and another member; on another member's private document: 404 and unchanged. (B5, B6)
5. `remove` of `MEMORY.md` (refused), of `ARCHIVE.md` and of another one. (B10)
6. `budget`: private and shared bot; an entry that ended yesterday in UTC-12 is not counted and still stored; the archive is not counted; sizes equal those of the text built by `build_agent_memory_prompt`. (B11-B17)
7. Unit, from TS `memory-context.test.ts:58-118, 343-600`: cut without splitting a character, bot tail kept, omitted documents named, limit 32 KB and four times a raised limit, ties by path, revision and content. (B14-B17)
8. Unit, from `memory-expiry.test.ts` and `memory-tools.test.ts:147-225`: all cases of the two blocks. (B13, B22, B23)
9. Suggestions: creator, owner, proposer and a third member; order; the archived bot. (B18)
10. Approve as it is, approve edited, approve a fact already held (no new revision, settled), reject; two reviewers at once; memory full leaves it pending. (B19-B24)
11. Approving at 23:30 UTC for a reviewer in Asia/Tokyo stamps the next day. (B22)
12. A listener sees `memory` after a review and nothing after an update. (B26)
13. Export order, one bot only, nothing. (B27)
14. `create_suggestion`: duplicate, eleventh, two equal ones at once. (B28)
15. Foreign space id, outsider, former member, signed out: refused on all seven.

## Traps

- The owner in the seal of `memory_documents` is the row's `userId`. Sealing an update with the caller's id makes the document unreadable for everybody.
- A sealed content that cannot be opened is an error. Never answer it as an empty text: the next save would replace the memory.
- `rakazo_memory`'s size check is not in TS. Only the add in B24 and the bot tools have a limit; the editor has none.
- TS sorts paths with `localeCompare`. Rust compares case-insensitively first, then by code unit; note it in a comment. Ties at this level only change which of two equally old documents comes first.
- The regular expression of the stamp uses a greedy `(.+)` up to the last `)`. Write it by hand from the right; there is no regex dependency in `rakazo-core`.
- `TIMESTAMPTZ` here, `timestamp` in the old database: read through `pg_timestamp::utc_timestamp`.

## Open points

None.
