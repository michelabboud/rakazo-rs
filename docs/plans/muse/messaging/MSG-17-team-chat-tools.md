# MSG-17 · Bot tools in a team chat: share a reply, link a message, delete a post

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, MSG-4, MSG-5 (P7, P12, P13), MSG-14 |
| Grade | **C** (who may delete): cases 8 to 13 are written before the run |
| Size | three tools; about 750 new lines |
| Files you may create or edit | `bins/worker/src/run_tools/team_chat.rs`, `crates/db/src/team_chat_posts.rs`, `bins/worker/tests/pg_team_chat_tools.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs` (between the area markers) and `crates/db/src/lib.rs`: one module line each |

**T** = `packages/adapters/src/messaging/team-chat/team-chat-tools.ts`.

## Scope
`broadcast_team_chat_reply`, `get_team_chat_message_link` (read only), `delete_team_chat_message`. Not in it: the normal answer (MSG-16), the platform requests (MSG-5).

## Today in Rust
Nothing. Reuse: `team_chat.rs` (MSG-14: conversation, thread id rule A1 of MSG-16, `team_chat_run_from_owner`), the sender of MSG-5, `split_outbound_body`.

## Tables
Reads `external_conversations`, `external_messages`, `messages`, `runs`, `space_members`. Writes `messaging_outbound` (kind `team`).

## What the database does itself
- `external_messages` and `external_conversations` cascade with bot and space. `messaging_outbound` has no foreign keys. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| C1 | Scope of a run: the conversation of its chat, with the run's space **and** bot, on a platform that is connected. "Waking message" = the conversation's message whose `runId` is this run or the run it was delegated from. "Addressed" = it is not `ambient` and not written by a bot. | T:80-143 |
| C2 | Offers. Broadcast: platform supports it, waking message is addressed and has a reply thread. Link: platform supports links. Delete: platform supports it. Broadcast and delete are hidden in background runs and in helpers. Today only Slack supports the three. | T:114-127, `packages/adapters/src/runs/tools/run-tool-selection.ts:143-170,372-374` |
| C3 | Definitions: names, descriptions and limits word for word: `message` trimmed, 1 to 12,000 characters; `message_id` optional, trimmed, 1 to 128. | `team-chat-tools.tool-definition.ts:4-45` |
| C4 | Broadcast checks in order. Text after removing secrets is empty: `message is required.` C2 not met: `Only a reply to a message in a team chat thread can be shared.` Run without source message: `This run has no message to reply to.` | T:432-443 |
| C5 | Key `team-chat-broadcast:<conversation>:<run>:<effect key>`; later parts add `#2`, `#3` (not `:`, because the effect key may itself end in `:<n>`). Parts already sent under their key are skipped. Only the first part goes to the channel too. | T:24-44,449-475 |
| C6 | After each part: insert or update its row as sent with the platform's id, thread, text and source message. A failed write is logged; the part counts as sent and the answer has no `message_id`. | T:493-513 |
| C7 | Answer `{ok: true, message_id, permalink?}`; a link that cannot be had is left out. | T:514-528 |
| C8 | Failure of a part. Refused for good: `The chat app rejected sharing that reply.` Anything else: `uncertain: true` and `Could not confirm whether the reply was shared to the channel. Check the channel before trying again.` Run stopped: `The run was cancelled.` | T:469-492 |
| C9 | First part not out: that error is the stored result. First part out: `{ok: true, message_id, partial: true, uncertain?, error: "Could not post every part of the reply. <C8>"}`, and the effect goes from `executing` back to `approved` or `intended` as it was, so a repeat sends only the missing parts. If the row moved meanwhile, the result is stored instead. | T:540-564 |
| C10 | As soon as the first part is out the run's state says "broadcast sent"; MSG-16 A5 reads the row, not the state. | T:463,512 |
| C11 | Link, target. Bad argument: `message_id must be a message id.` Not supported: `Message links are unavailable in this conversation.` No id: the waking message, else the newest message of the conversation. With id: a received message by its id or by its copy's id; else one of the bot's posts (C13) by its row id, else the oldest part of the reply with that source message. | T:573-617 |
| C12 | Link, answers: `No such message in this conversation.`, `The chat app could not link that message.`, `The chat app has no link for that message.`, or `{ok: true, permalink}`. | T:617-632 |
| C13 | The bot's posts here: rows of kind `team`, status sent, non-empty platform id, whose thread id is this channel or starts with it and `:`, and which also answer a message of this chat, or a message of this conversation (`external-message:<id>`), or are a broadcast of it. Newest first by time and id, 50 per page, at most 20 pages. | T:165-323 |
| C14 | Who a post was written for: the sender of the message it answered, found through the row's key; for `team-chat-broadcast` and `team-chat-run` through the run, then run by run (`delegatedFromRunId`, else the run of the message its source message answers), up to 100 steps, no circle. Nobody if that message was overheard, written by a bot, or part of a batch. | T:329-418 |
| C15 | Who may delete: in a run that was not started from a channel, the bot's creator or an owner of its space may delete every post. Everyone else only posts written for them, and only in a run whose waking message is addressed and not a batch. Otherwise `Only the person this post was written for or the bot's owner can delete it.` | T:644-653,713-727 |
| C16 | What is deleted. With id: that one row, or every part of the reply with that source message; known but not theirs: C15's text. Without id: their newest reply in the thread being answered, else the newest here; always all its parts, read together also when they lie on two pages. Nothing: `No message you sent in this conversation matches.` | T:300-323,421-430,654-674 |
| C17 | Deleting: one part after the other; after each success its platform id becomes empty (status stays `sent`, so nothing sends it again). First failure or a stop ends it. All: `{ok: true, deleted_count}`. Some: with `partial: true` and `Could not delete every part of that message.` (after a stop followed by ` The run was cancelled.`). None: `The chat app could not delete that message.` or the stop text. Not supported: `Deleting messages is unavailable in this conversation.` | T:635-711 |

## Access
Everything starts from the conversation of the run's own chat with its space and bot; no argument names a conversation. C15 is decided before the effect is claimed.

## Transactions and order
Check → claim the effect (TOOL-1) → request → own short write per part. No request while a transaction is open.

## Build steps
1. `team_chat_posts.rs`: C13, C14, C16 as queries with tests. 2. The tools. 3. One line in `mod.rs`.

## Acceptance tests
`bins/worker/tests/pg_team_chat_tools.rs` with a local HTTP server:
1. Offer table: mention in thread, mention in channel, ambient, another bot's message, background run, helper, Telegram. (C2)
2. Broadcast in three parts: first with the channel flag, rows and keys; answer with link. (C5 to C7)
3. Second part fails: partial; the repeat sends parts two and three only. (C9)
4. First part refused; first part times out; row write fails. (C6, C8)
5. Secret in the text is removed before sending; only a secret: C4's text. (C4)
6. Link: waking, by received id, by copy's id, by own post, foreign conversation: not found. (C11, C12)
7. Channel ids where one starts with the other: no mix. (C13)
8. Requester deletes the post written for them, all parts. (C14 to C17)
9. Another person in the same channel: refused, no request. (C15)
10. Bot's creator from the app: any post; the same person from the channel: only theirs. (C15)
11. Space owner; plain member from the app: refused. (C15)
12. Delegated answer over two bots belongs to the first asker; a circle ends with nobody. (C14)
13. Batch and overheard runs may delete nothing. (C14, C15)
14. Reply split over a page border; 1,001 newer posts of others: not found. (C13, C16)
15. Part two of three fails: count, partial; the next call deletes the rest. (C17)

## Traps
- A key `…:2` of a broadcast is a second identical call, not a second part.
- `LIKE` patterns: channel ids contain `_`; compare with `starts_with`.

## Open points
- C9 needs the framework to accept an answer without storing it. If TOOL-1 offers no such result, report it; do not store a partial answer as final.
