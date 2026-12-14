# ACC-11 · Search in a space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 |
| Grade | **B** (one query decides for five kinds of row who may see them; deep review of the SQL) |
| Size | 1 procedure; about 850 new lines without tests |
| Files you may create or edit | create `crates/core/src/search_text.rs`, `crates/db/src/space_search.rs`, `bins/api/src/rpc_search_pg.rs`, `bins/api/tests/pg_space_search_acceptance.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod search_text;` · `crates/db/src/lib.rs`: `pub mod space_search;` · `bins/api/src/lib.rs`: `mod rpc_search_pg;` · `rpc_account_pg.rs` `dispatch`: `"search/query"` |

## Scope

`/rpc/search/query {q}` → `{hits}` in PostgreSQL mode, complete: conversations, files, routines, messages, links.

Not in it: the bot's own history search and memory search; collections search (MEM-2); writing search tokens (exists).

## Today in Rust

- `bins/api/src/store_pg.rs:1273` `search_thread_messages` answers `search/query` today: message hits only, from the latest 1,000 messages, matched by words. `bins/api/src/rpc_misc2.rs` calls it in `pg_search_query`. This package replaces it for `/rpc/search/query`; leave both functions in place, remove nothing, and name in the report that the old ones have no caller any more.
- Reuse: `rakazo_auth::content_crypto::{query_search_tokens, SearchTokenDomain}` (439; `Prefix`, and the domain for pairs of Chinese characters), the key ring's read of all key versions of a space (as `content_migration.rs` uses it), `open_json_column` in `store_pg.rs:1047` for how a row is opened, contract types in `crates/contracts/src/threads_search.rs`.
- Routine visibility: `bins/api/src/routine_conversations.rs:16` `routine_visible_sql!`. Compare it with Q6; the SQL of this package is in `crates/db`, so write the condition there once more with a comment naming the macro.

## Tables

Read only: `bots`, `chat_groups`, `chat_group_members`, `threads` (`botId`, `memberBotId`, `memberUserId`, `groupId`), `messages` (`blocks`, `searchTokens` int[] null, `seq`, `createdAt`), `artifacts` (`name`, `mimeType`, `size`, `botId`, `groupId`, `memberUserId`), `routines` (`name`, `prompt`, `memberUserId`, `userId`, `threadId`).

## Behaviour

TS: **Q** = `apps/api/src/content/search.ts`, **T** = `packages/core/src/primitives/search.ts`.

| Id | Rule | TS |
|---|---|---|
| Q1 | `q` at most 200 UTF-16 units, else the validation answer. Trimmed. Empty, or with a NUL character: `{hits: []}`. | `packages/contracts/src/threads/search.ts:4-5`; Q:183-185 |
| Q2 | Database patterns: `%`, `_` and `\` of the query are escaped; comparison ignores case (`ILIKE`). | Q:186-189; T:90-92 |
| Q3 | Bots of the space, not archived, whose name or description contains the query: at most 5. Hit `conversation` with `botId`, `botName`, `title` = name, `snippet` = description, or the display name when it is empty. | Q:211-234 |
| Q4 | A group counts in this search only when it is not archived and still has `GROUP_MEMBER_MIN` or more members that are not archived. Such groups whose name contains the query: at most 5. Hit `conversation` with `groupId`, `groupName`, `title` = name, `snippet` = display name. | Q:236-273 |
| Q5 | Everything else shares a budget of 25 minus the number of conversation hits. As soon as it is used up, the later steps are skipped. | Q:275-276, 320, 361, 393, 434 |
| Q6 | Order of the steps: files of bots, files of groups, routines, messages of bot chats, messages of group chats. | Q:278-436 |
| Q7 | File of a bot: name contains the query, not in a group, bot not archived, shared or the caller's own (`memberUserId`), type not one of the hidden ones; at most 25 rows. It becomes a hit only when a message **in the chat that the caller sees of this bot** names the file's id; the newest such message gives `messageId` and `seq`. `title` = name, `snippet` = `<type>, <size> bytes`. | Q:278-318, 137-175; `packages/db/src/artifacts/artifact-versions.ts:11-14` |
| Q8 | File of a group: the same for the groups of Q4, with a message in the group's chat. | Q:322-359 |
| Q9 | Routine: name or prompt contains the query, bot not archived, and visible to the caller: own private ones; shared ones of a bot in shared mode; shared ones the caller created; shared ones of a group chat. At most 25. `title` = name, `snippet` = Q14 of the prompt, `routineId`. | Q:363-391; `packages/db/src/bots/member-threads.ts:159-168` |
| Q10 | Chats whose messages are searched: the one chat of each not archived bot that the caller sees (shared mode: the bot's own thread; private mode: the caller's member thread), and the chats of the groups of Q4. Messages with a `delivery` block never count. | Q:29-33, 397-419 |
| Q11 | Candidates of a message: rows with search tokens match when they contain every `Prefix` token of one key version. Rows without tokens match by `blocks::text ILIKE` with the query escaped as JSON text and then Q2. For queries with Chinese characters the pair tokens are a second, separate predicate. | Q:42-75; `packages/db/src/encryption/content-encryption.ts:235-236, 674-677`; T:95-97 |
| Q12 | Pages, newest first by `createdAt`, then `id`. No encryption keys in the space: one page of 25, plain text only. Tokens: up to 5 pages of 100. Query too short for any token: the newest 200 rows that have tokens or match as plain text. With pair tokens: the newest 500 of each predicate, joined, without duplicates, in pages of 100. | Q:49-74, 93-135 |
| Q13 | Every candidate is opened and checked in memory. For each `text` block: contains the query (lower case) → hit `message` with `snippet` Q14; each different link in it that contains the query → hit `link` with `title` and `url` = the link. No text block matched but the JSON of the blocks does → one hit `message` whose `snippet` is the query. | Q:441-498; T:75-82 |
| Q14 | Snippet: 120 UTF-16 units, starting up to 40 before the match, moved to the next word start within 15, never in the middle of a character or a surrogate pair, `…` where text was cut. Offsets are mapped back when lower case changes the length (`İ`). No match: the plain start of the text. | T:99-136 |
| Q15 | Links: `http://` or `https://`; the pattern, balanced brackets, trailing punctuation, bold marks and the single quote rule as cited; each link once for a text. | T:15-73 |
| Q16 | No hit twice: same kind, bot, group, message, file, routine and link. | Q:191-208 |
| Q17 | `title` of a message hit = name of the bot or group. A group hit has no `botId`. At most 25 hits in all, conversations first. | Q:438, 454-458 |

## Access

Only the space of the session. Another member's private chat with a bot, files of it and private routines never give a hit, not even their title. Paused or left space: the answer of every other procedure.

## Transactions and order

One read-only tenant transaction for the database reads of each step. Opening rows happens after the rows are read. When the client goes away the handler future is dropped; do not spawn the search.

A row that cannot be opened: what TS does is an error for the whole search (the key ring refuses). Keep that: 500 and one log line with the message id.

## Build steps

1. `search_text.rs`: `escape_search_wildcards`, `escape_json_search_wildcards`, `matches_search_query`, `extract_links`, `snippet_around_match`. Offsets in UTF-16 units. Unit tests with the cases of `packages/core/src/primitives/search.test.ts`.
2. `space_search.rs`: `pub async fn query(pool, ring: Option<&ContentKeyRing>, actor, query: &str) -> Result<Vec<SearchHit>, _>` with one private function for each step of Q6.
3. Handler. Write the token predicate as `m."searchTokens" @> $n::int[]`, the form that the index of the deployed database serves.

## Acceptance tests

1. One space with a bot, a group, a file in a chat, a routine, a message and a link, all containing `Quartz`: six hits in the order of Q6, literal JSON; again after a restart. (Q3-Q9, Q13, Q17)
2. Encrypted and plain messages mixed; after a key change messages of both key versions are found. (Q11)
3. Query of one letter; query of two Chinese characters in the middle of a sentence. (Q11, Q12)
4. `%`, `_`, `\` and a quotation mark in the query find only themselves. (Q2, Q11)
5. 120 messages that share the words but not the phrase, and an older one with the phrase: found. (Q12, Q13)
6. Private bot of two members: each finds only their own messages and files; the shared thread of a bot in private mode gives nothing. Private routine of another member: nothing. (Q7, Q9, Q10)
7. Archived bot, archived group, group with too few active members: no hit of any kind. (Q4, Q7)
8. File that no message names: no hit. Screenshot type: no hit. (Q7)
9. 30 matching messages and 5 bots: 25 hits, the 5 first. (Q5, Q17)
10. Two links in one message, one of them twice: two hits. Link in `**…**` and in brackets. (Q15, Q16)
11. Text with `İ` and an emoji at the cut. (Q14)
12. 201 characters refused; blanks: empty list; signed out 401; another space's content: nothing. (Q1)

## Traps

- `toLowerCase` and `to_lowercase` are both full Unicode lower case; do not use ASCII functions.
- The 5 bots and 5 groups come without an order in TS. Order them by `createdAt`, `id`, so that answers are stable.
- Names of bots are not sealed; message blocks are. Never look for a name in the tokens.

## Open points

- None about the index: `messages_searchTokens_idx` is a GIN index and serves `@>`. Test 1 may check with `EXPLAIN` that it can be used (`SET LOCAL enable_seqscan = off`).
- The last match of Q13 is on the JSON text of the whole list of blocks; key names count too (query `text` finds every message). This is TS's behaviour.
