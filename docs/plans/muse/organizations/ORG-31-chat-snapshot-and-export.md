# ORG-31 · Opening a chat: snapshot, head, export

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T2 (computer status on PostgreSQL), ORG-15 (`run_retry`: the question whether a reply can be retried), ORG-9 (group members) |
| Grade | **B** (one consistent read; the app opens every chat with it). Run it early |
| Size | 3 procedures; about 950 new lines without tests |
| Files you may create or edit | create `crates/core/src/messages/{live,product_text}.rs` (with `mod.rs` if the folder is new), `crates/auth/src/chat_export.rs`, `crates/db/src/thread_snapshot.rs`, `bins/api/src/rpc_thread_reads_pg.rs`, `crates/auth/tests/chat_export.rs`, `bins/api/tests/pg_thread_snapshot.rs`; edit `bins/api/src/store_pg.rs` (only: let `thread_messages` run on a given connection), `crates/db/src/run_retry.rs` (only: make the question public), `bins/worker/src/messaging_delivery/mirror.rs` (only: use the moved `product_text_lines`) |
| Shared lines | module lines in `crates/core/src/lib.rs`, `crates/auth/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs` · `bins/api/src/app.rs`: mount in PostgreSQL mode · `bins/api/src/pg_procedures.rs`: `threads/get`, `threads/head`, `threads/exportMarkdown` |

**N** = `apps/api/src/threads/thread-snapshot.ts`, **V** = `packages/core/src/messages/events.ts`, **X** = `apps/api/src/threads/chat-export.ts`, **T** = `apps/api/src/routes/threads.ts`, **L** = `packages/db/src/threads/thread-listing.ts`, **Y** = `apps/api/src/threads/thread-retry.ts`.

## Scope

`/rpc/threads/get`, `/rpc/threads/head`, `/rpc/threads/exportMarkdown`.

Not in it: `threads/messages` and the event stream (both work); writing progress events (TOOL-9).

## Today in Rust

- Memory only: `thread_head` (`rpc_threads2.rs` 960), `thread_get` (977), `threads_export_markdown` (`rpc_registry_fill.rs` 3270) with a reduced text per block.
- Reuse: `store_pg.rs` `thread_messages` (2248), page size 100; `resolve_chat`; `crates/auth/src/content_rows.rs` `history_message_text` (383); `product_text_lines` in `bins/worker/src/messaging_delivery/mirror.rs` (185): move it to `crates/core/src/messages/product_text.rs` and let both use it; `ThreadSnapshot` in `crates/contracts/src/threads.rs` (112); the computer status of T2. If TOOL-9 already has the functions of V1 to V4: reuse them.

## Tables

Read only: `threads`, `messages`, `events`, `runs`, `routines` (name), `bots`, `chat_groups`, `chat_group_members`, `computers`, `computer_execution_leases`, `space_members`.

## Behaviour: `head` and the frame of `get`

| Id | Rule | TS |
|---|---|---|
| H1 | `head`: not for archived targets. `{threadId, cursor}`; cursor = highest `events.seq` of the thread, or -1. | T:222-225; `apps/api/src/threads/thread-target.ts:441-448` |
| G1 | `get`: archived targets too. Everything below is read in one transaction after `SELECT id FROM threads … FOR SHARE`; the answer also has `spaceId`. | T:226-234; N:22-26, 38-40, 158-160 |
| G2 | Newest 100 messages and `olderCursor`, exactly as `threads/messages` without `before`. | N:43 |

## Behaviour: a bot's chat

| Id | Rule | TS |
|---|---|---|
| B1 | `activeRuns`: runs of this bot with one of the five active statuses; trigger not `tickets`, or waiting (`waiting_input`, `waiting_takeover`); in this thread, or a `background_helper` run with `waiting_input` whose source message is in this thread. Newest first by (`createdAt`, `id`). | N:49-72 |
| B2 | `run`: of these the first `waiting_takeover`, else the first `running`, else the first `leased`, else the first. None: the newest run of bot and thread that is active or `failed`, trigger not `tickets`. | N:73-84, 93, 273-283 |
| B3 | Is it `failed`, it counts only while it is the newest by (`createdAt`, `id`) among `failed`, `completed`, `cancelled` of bot and thread, trigger not `tickets`. Else `run` is null. | N:94-111 |
| B4 | Live events come from the `activeRuns` without trigger `bot_message`. | N:112-132 |
| B5 | `computer`: for a private bot the viewer's own computer (its scope key as T2 builds it), else the bot's; read inside the lock, with the work state and "shared" of T2. | N:28-37, 85-91, 154 |

Answer: `botId, threadId, cursor, messages, olderCursor, run, activeRuns, computer, spaceId`.

## Behaviour: a group

| Id | Rule | TS |
|---|---|---|
| U1 | `activeRuns`: as B1 for all bots of the thread, but trigger neither `bot_message` nor `tickets`, or waiting. Newest first by `createdAt`. | N:168-192 |
| U2 | Newest ended run: of the 50 ended runs of the thread (trigger as U1) with the latest `updatedAt`, the one with the latest `completedAt` or, without it, `createdAt`; then `createdAt`; then `id`. Is it `failed` and no active run is its retry: `run` = this one. | N:193-203, 226-239, 285-298 |
| U3 | Else `run` = the first waiting active run, else the first active one, else null. | N:246, 260, 265-271 |
| U4 | `members[].status`: status of the bot's active runs in **any** thread: waiting before `running` before `leased` before the newest; none: `idle`. | N:204, 250-253; L:28-55 |
| U5 | Retry is offered to a viewer only for a bot that still is a member. | N:234-238 |

Answer: `groupId, groupName, members, threadId, cursor, messages, olderCursor, run, activeRuns, spaceId`.

## Behaviour: runs and live rows

| Id | Rule | TS |
|---|---|---|
| M1 | A run: `id, userId, botId, threadId, taskId, status, trigger, routineId` or null, `routineName` only with a routine, `modelProvider, modelId, error, startedAt, completedAt, createdAt`. Only `run` can have `retryable: true`. | N:319-369 |
| M2 | `error` of a failed run: trimmed, empty → null, at most 300 characters as V:308-340 cuts it (a summary of several models is cut per model). Use MOD-24's reading of provider errors if it landed; before that only the cut to 300 and `…`. | N:360-364; V:293-340 |
| M3 | `retryable`: Y:50-85, the question ORG-15 Y4 asks, for this viewer. | N:319-329 |
| V1 | Event types: `thread.progress`, `thread.subagent`, `run.waiting_input`, `computer.takeover.requested`, `agent.tool.called`, `agent.tool.completed`, by `seq`. | N:119-130 |
| V2 | Per run one live row, id `progress:<run>`; `thread.progress` and `agent.tool.called` (not `ask_user`) change it by the rules V:346-400, 532-539, 610-634, 654-661; its `seq` and time are those of its last event. `run.waiting_input` and `computer.takeover.requested` remove it. | V:53-74, 119-144, 167-191, 200-210 |
| V3 | Per helper one row, id `subagent:<agentId>`, from its last `thread.subagent`. When its run pauses, or its run is not `running`, a helper still `running` becomes `failed` with result `stopped`. | V:76-82, 152-178, 212-232, 663-680 |
| V4 | Added after the stored messages: live rows with a `progress` or `steps` block; helper rows unless a stored message has a `subagent` block of the same id. | N:300-317 |

## Behaviour: export

| Id | Rule | TS |
|---|---|---|
| E1 | Archived targets too. More than 20,000 messages, or an answer over 16 MiB as JSON text `{"json":{…}}`: 422 "This chat is too long to export", code `chat_too_long`. The count is checked before reading. | X:21-29, 226-262 |
| E2 | Pages of 500, oldest first, without messages of runs between bots (as `threads/messages` with `includePeerRuns: false`). | X:234-236 |
| E3 | File name: name in NFKC, lower case, every run of characters that are not letter, mark or number → `-`, no `-` at the ends, first 80 UTF-16 units, then `-chat.md`; nothing left: `chat.md`. | X:31-40 |
| E4 | First line `# <name>`; then per message `**<sender>** · YYYY-MM-DD HH:MM UTC`, its text, its files as `- <name>`, separated by empty lines; one line feed at the end. | X:197-220 |
| E5 | Left out: messages with a `delivery`, `bot_message_sent` or `bot_message_received` block; messages without text and files. | X:207-212 |
| E6 | Sender: the author's name; for a bot its present name in this space, in a bot chat else the bot's name; else `—`. | X:213, 237-255 |
| E7 | Text per block: the table X:42-178, kind by kind. An unreadable or unknown block gives `history_message_text`. Each part: leading empty lines and trailing space removed, empty parts dropped. | X:184-195 |
| E8 | "One line" = every run of white space → one space, trimmed. | X:222-224 |

## Access

As `threads/messages`: `resolve_chat` with archived allowed (`head`: not). A private chat belongs to its member alone, and B5 never shows another person's computer.

## Transactions and order

`get`: one read transaction, time limit 15 s, `FOR SHARE` first. Writers hold the same row `FOR UPDATE`, so cursor and content fit together. The queries may run one after the other. No lock for `head` and export.

## Build steps

1. `messages/live.rs`: pure `project(events, runs) -> Vec<ThreadMessage>` (V2, V3) and the reducer, with the cases of `packages/core/src/messages/events.test.ts` that concern them. 2. `thread_snapshot.rs`: the reads; pure `pick_bot_run`, `pick_group_run`, `latest_ended`. 3. `rpc_thread_reads_pg.rs`. 4. `chat_export.rs` in `crates/auth`, beside `content_rows.rs`: there are `history_message_text`, `unicode-normalization` and `unicode-properties`; no new crate. A `match` over all kinds of `MessageBlock` without a catch-all arm. 5. Export handler.

## Acceptance tests

1. Empty chat: cursor -1, no messages, `run` null. (H1, G1)
2. 150 messages: the newest 100 and a cursor that continues without a gap. (G2)
3. Table of run states for B1 to B3: ticket run working and waiting; helper run waiting here and elsewhere; failed, then completed; failed and cancelled with the same `createdAt`.
4. Group: U1 to U5, with a failed run while another bot works, with its retry active, with a bot that left.
5. Live rows: text, tool, text; reset; question; takeover; helper that ran when its run ended; helper with a stored card. (V2 to V4)
6. A writer that adds messages in a loop while 200 snapshots are read: every snapshot contains the message of its cursor. (G1)
7. Private bot with two members: each sees their own chat and computer. (B5)
8. Error texts of 5, 300 and 5,000 characters. (M2)
9. Export: one message of every block kind against a saved file; names `Ada`, `Žofie & Co`, `日本語`, `!!!`; 20,001 messages (count from a test constant). (E1 to E8)
10. Archived bot and group: `get` and export answer, `head` 404. Another member, another space: 404.

## Traps

- B2 reads runs of this bot only; U2 all runs of the thread.
- `updatedAt` chooses the 50, `completedAt` ranks them.
- E3 keeps marks and numbers of every script. `char::is_alphanumeric` leaves combining marks out; use the general category groups L, M and N of `unicode-properties`.
- A missing value is left out where the contract says optional, and `null` where it says nullable: `routineId` is null, `routineName` is absent.

## Open points

None.
