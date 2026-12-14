# MEM-15 · Searching and reading earlier chat messages in a run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-3 |
| Grade | **C**: decides which chats a run may read. Tests 1 to 6 must exist and fail before the run starts |
| Size | 2 tools; about 1,300 new lines without tests |
| Files you may create or edit | create `crates/db/src/history_scope.rs`, `crates/db/src/history_search.rs`, `crates/db/src/history_read.rs`, `crates/core/src/history_text.rs`, `bins/worker/src/run_tools/history.rs`, `bins/worker/tests/pg_run_history_tools.rs` |
| Shared lines | `crates/db/src/lib.rs`: three `pub mod` lines; `crates/core/src/lib.rs`: `pub mod history_text;`; `bins/worker/src/run_tools/mod.rs`: `mod history;` and one line between `// areas:start` and `// areas:end` |

## Scope

`search_history` and `read_history`: which messages a run may see, the search with its pages, reading around a message with the runs and files linked to it.

## Today in Rust

No such tool. `rakazo_auth::content_rows::{history_message_text, history_search_text}` (383, 457) and `rakazo_auth::content_crypto::{search_terms, query_search_tokens, SearchTokenDomain::Word}` exist: use them. The signed-in person's thread search is a different function with other rules; leave it.

## Tables

Read only: `messages` (`blocks` sealed, owner = `threadId`; block kinds, `channelId` and ids stay readable in `blocks`; `"searchTokens"` int[]), `threads`, `bots`, `chat_groups`, `chat_group_members`, `steering_messages`, `runs`, `artifacts`.

## Behaviour

Below `/home/michel/projects/rakazo/packages/`: H = `db/src/history/history-retrieval.ts`, HT = `history-text.ts` beside it, K = `contracts/src/threads/history.ts`, T = `adapters/src/runs/tools/run-tools-memory.ts`, D = `adapters/src/tools/builtin-memory.tool-definition.ts`.

### What a run may see

| Id | Rule | TS |
|---|---|---|
| V1 | Own chat: the run's chat, in the run's space, when the bot is the chat's `"botId"` or `"memberBotId"`, or is a member of the chat's unarchived group. The bot is in the space and not archived. | H 198-209 |
| V2 | A message that waits for this bot is hidden: a `steering_messages` row for the message and the bot with `"runId"` null. In other chats "this bot" is that chat's bot, for groups the run's bot. | H 172-182 |
| V3 | Run from a messaging channel: only user messages with a block `{kind: "channel_message", channelId}` of this channel, and bot messages whose run's source message in the same chat has such a block. | H 210-222 |
| V4 | Routine run: only the owner's own user messages whose blocks are an array, all with a kind and none a channel message; and this bot's replies of runs of the owner with trigger `user`, `follow_up` or `routine`. | `db/src/threads/messages.ts:76-96`; T 97 |
| V5 | Other chats (`my_chats`) are allowed only when the run's trigger is `user` or `follow_up`, its source message (for a helper: the one of the run it came from) is a user message in this chat, nothing about the run comes from a channel, the chat has no outside conversation, and the sender is the owner. The right is lost for the rest of the run when an outside message was received during the run. | T 50-62, 84-86; `adapters/src/runs/assembly/run-assembly-capabilities.ts:773-782` |
| V6 | With V5: chats of the space that are the chat of an unarchived shared bot; the private chats of the **run's private member** with unarchived private bots (none when the run is not in a private chat); unarchived groups. | H 183-197; T 94-95 |
| V7 | Without V5 a search in `my_chats` fails with `my_chats is available only in direct human app runs; use this_chat.`, and a read of another chat answers like an unknown message (R1). | H 435-437, 635-638 |
| V8 | In the own chat only messages before the run's source message are searched; with the context strategy `current`, or without a source message, those before the chat's next number. In `my_chats` also only messages older than the run. `read_history` has neither limit. | `adapters/src/runs/assembly/run-assembly-records.ts:355-365`; H 459-462, 494-495 |

### Search

| Id | Rule | TS |
|---|---|---|
| S1 | Null and blank arguments count as not given. Then K 46-57 (folds `query` and `queries`), K 68-94 (types, limits, texts), dates K 5-11: a plain date is midnight UTC. Invalid: `{error}` in the form TOOL-1 uses for arguments. | T 64-74, 99-109; K 1-94 |
| S2 | Page size: given or 10, at most 8; with `kinds` alone at most 5. | H 438-442, 252-256 |
| S3 | A sealed row is a candidate when its tokens contain all word tokens of one query under one key version of the space. A row without tokens is a candidate by the full text of H 166-167, also with `.`, `_`, `-` in the query turned to blanks. | H 236-251; `db/src/encryption/content-encryption.ts:235-236` |
| S4 | Each candidate is opened. A query matches when every term is in the terms of `history_search_text`. A row with tokens and no match is skipped; a row without tokens stays. At most 20 reads of (page size + 1) rows; after that the page goes on from there. | H 496-539 |
| S5 | `kinds` are joined with OR: H 464-478. `botId`: the chat's bot, or an unarchived member of its group. `before` excludes, `after` includes the moment. | H 464-495 |
| S6 | One `query` in this chat: pages by message number, newest first. `queries` or `my_chats`: newest first by time and id, with an offset up to 10,000; `beforeSeq` then limits only the own chat. | H 438, 494, 511-527 |
| S7 | Answer fields and their conditions: H 574-619. `nextSearch` repeats exactly the given filters. | H 550-620 |
| S8 | Note on an empty page: H 76-87. The hint about tool work only without dates, `botId`, cursor and offset, and only if the visible chats have a reply with steps. A `kinds` search has no note. | H 541-572, 401-409 |
| S9 | Excerpt: up to 800 UTF-16 units of `history_read_text`, from 40 before the hit. The hit is the phrase, else the first word found, else, with two or more words, the window with the most different words and then the shortest span. Never inside a surrogate pair. | H 265-330 |

### Read

| Id | Rule | TS |
|---|---|---|
| R1 | The message must be visible by V1 to V7, else the empty answer of H 663-673. | H 635-673 |
| R2 | `around`: from the message's number minus half the limit (rounded down) upwards; `older`, `newer`: without the message. Limit at most 5, also when 20 is given. With `textOffset` or `attachmentOffset`: this message only. Result in ascending order. 2,000 units for each message. | H 639-692, 783-789 |
| R3 | Runs: those whose source message is on the page, or that wrote a bot message on the page; in this chat; of this bot unless it is a group; by id, 5 at a time with `nextRunId`. In a channel run the source message must be of the channel. `linkedRunId` gives one of them only. | H 693-739 |
| R4 | Outcomes: visible bot messages of these runs by number, 5, after `outcomeAfterSeq`. Files: artifacts of these runs in the space and the group or bot, without hidden types (`db/src/artifacts/artifact-versions.ts:8-14`), by id, 5, after `artifactAfterId`. | H 740-782 |
| R5 | `snapshots` for each message: H 795-815. `version` is the SHA-256 of the blocks' JSON. | H 795-815 |

### Both

| Id | Rule | TS |
|---|---|---|
| B1 | `history_read_text`: HT 42-50; steps in full as `core/src/messages/attachments.ts:190-240` with `full`, products as `core/src/messages/product-text.ts:10-37`. | HT 33-80 |
| B2 | Files: `file` and `image` blocks whose artifact still exists in the space: id, name, type, size, and the path `attachments/<id><extension>`. At most 20 in one answer. | H 341-398, 115-127 |
| B3 | The JSON is at most 10,000 bytes. While it is larger: drop the last file of the message with most files if it has more than 4; else cut the longest text to half; else drop files. Cut texts and lists say where they continue. A search that does not fit with its size is built again with 5. | H 88-159, 621-626 |
| B4 | Then secrets are replaced. If the JSON is now over 11,000 bytes: `{untrusted: true, error: "Redacted history exceeds the response budget. Retry with limit 1 or a narrower linked run."}` | T 110-118 |
| B5 | The listed files are queued for the copy to the bot's computer before its next computer tool. | T 119-130 |
| B6 | Both are read only, parallel, and mark the run as T1-18 says. Offered in every run except one that only made a bot and a routine on its owner's own computer. The definition without `my_chats` when V5 is false. | D 14-87, 173-214 |

## Access

V1 to V8 are the access rules. Build them once in `history_scope.rs` as SQL with bound values, and use this one function for anchor, neighbours, outcomes and the tool-work check. No handler checks after the read.

## Transactions and order

One read-only transaction for each call with a statement limit of 10 s. Keys are loaded first. Opening happens after the rows are read. The check of V5 for outside messages is read again at each call.

## Build steps

1. `history_text.rs`: `read_text(blocks)`, `excerpt(text, query, max, offset)`, `text_boundary`; offsets are UTF-16 units. Product lines: move the private `product_text_lines` of `bins/worker/src/messaging_delivery/mirror.rs:185` only if it gives the same text; else write it here and leave that file.
2. `history_scope.rs`: `HistoryScope` and `push_visible(&mut QueryBuilder, &HistoryScope, target)`.
3. `history_search.rs`, `history_read.rs`: return the response as typed structs; `fit(&mut response) -> bool` shared.
4. `run_tools/history.rs`: arguments, V5, B4, B5.

## Acceptance tests

1. Table of chats against runs: own chat, other shared bot, own private chat, **another member's private chat**, group with and without the bot, archived bot, archived group, other space; each with search and read. (V1, V5-V7)
2. A run in a shared chat with `my_chats`: no private chat at all, also not the owner's. (V6)
3. Run from channel A: nothing of channel B, of app users, or of replies to them. (V3)
4. Routine: no message of another member, no channel message, no reply to another member. (V4)
5. The right of V5 ends when an outside message comes in between two calls of one run. (V5)
6. A message waiting for the bot is hidden from search, read and neighbours. (V2)
7. Rows sealed under two key versions and plain rows in one chat: all found, no duplicates. Two words in two messages: no hit. (S3, S4)
8. 45 token collisions before a real hit: found, page full. More than the limit of reads: partial with `nextSearch`, which finds it. (S4)
9. All notes of S8 word for word. (S8)
10. Follow `nextSearch` to the end for one query, two queries and `kinds` alone: each message once. (S6, S7)
11. Excerpts with `İ`, an emoji at the cut, and words far apart. (S9)
12. Read: a run with 6 files and 6 replies through its cursors; a deleted file is gone. (R3, R4, B2)
13. Answer of five messages with 2,000 units of quotes each and 25 files: under 10,000 bytes, offsets lead to the rest. (B3)
14. Secret in an old message: replaced; with growth over the limit the text of B4. (B4)

## Traps

- V6 uses the member of the private chat, not the run's user. They differ in a shared chat.
- `history_search_text` (search) and `history_read_text` (answer) are different texts.
- In a search by offset the next offset counts candidates, not hits.
- The full-text index `messages_history_search_products_idx` is used only when the query has exactly its expression (H 166-167). Copy the expression unchanged and check the plan with `EXPLAIN` in a test.
- `channelId` in a block is compared as a value inside `blocks @> $1::jsonb`, never by string building.

## Open points

- B5: if no queue for earlier files is merged (computer area), keep the list in the run state as `earlier_files` and name it in the report.
