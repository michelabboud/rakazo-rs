# TOOL-35 · Reactions, follow-ups and skipped pictures

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-11 (`answer_with_text_in`), ORG-12 and ORG-13 (messages to a busy bot, steering), ORG-14, TOOL-32 (giving back the screen; until then T35-13's hand-over answers without releasing) |
| Grade | B |
| Size | 3 procedures · about 750 new lines without tests |
| Files you may create or edit | new: `crates/db/src/reactions.rs`, `bins/api/src/rpc_reactions_pg.rs`, `bins/api/tests/pg_reactions.rs` |
| Shared lines | allow list: `threads/react`, `threads/skipImage`, `threads/followUp`; their dispatch arms; module lines |

## Scope

`threads.react`, `threads.skipImage`, `threads.followUp`. The activity list (`runs.list`) is MEM-30.

## Today in Rust

All three are missing with PostgreSQL. Sending to a chat exists (`bins/api`, threads): reuse its way to find the target and to start a run.

## Tables

`runs`, `tasks` (prompt sealed), `messages` (blocks sealed), `threads`, `chat_groups`, `bots`, `steering_messages`, `routines`, `events`.

## Behaviour

`X` = `apps/api/src/threads/thread-reactions.ts`, `Q` = `apps/api/src/routes/threads.ts`, `G` = `apps/api/src/threads/thread-images.ts`.

### `threads.react`

| Id | Rule | TS |
|---|---|---|
| T35-10 | One transaction, locks group → thread. The message must be in this chat. The same nonce again: nothing new, but a hand-over of the screen that was not finished is given back again. | X:33-72 |
| T35-11 | The reaction is a user message with the emoji as text and `replyToMessageId`; event with author. It is saved even when no turn may start (no model set up and the bot has none of its own; a teaching session holds the chat). | Q:386-407; X:73-116 |
| T35-12 | A turn starts only when: the message was written by a bot that is in this chat, and nothing but reactions came after it (at most 50 looked at; an unreadable message counts as something else). | X:126-150 |
| T35-13 | 👍 to the run that waits for the person at the screen, whose person is the actor, and no other run holds the chat: steering message for that run; after the commit the screen is given back. | X:176-195, 117-123 |
| T35-14 | 👍 or 👎 to the question of a run that waits for an answer and whose person is the actor: answer `yes` or `no` through TOOL-11. Cards for approval and secrets are not answered by a reaction. | X:196-217 |
| T35-15 | Another run holds the chat: no turn. A reaction turn of this bot in this chat within the last 30 s that was not cancelled: no turn. | X:218-231 |
| T35-16 | Otherwise task with the emoji, run with trigger `reaction`, the nonce of a sent message, `sourceMessageId`; older queued runs that this one replaces are cancelled as when sending. Answer `{ok, runIds}`. | X:232-258, 117-123 |

### `threads.skipImage`, `threads.followUp`

| Id | Rule | TS |
|---|---|---|
| T35-20 | Only the author of the user message. Thread locked. Picture or message missing, or blocks not all readable: 404 `Image attachment not found.` Already skipped: no change, no event. Else `skipModel: true` on that picture and event `thread.message.updated`. | G:14-63 |
| T35-21 | `followUp`: another chat than `expectedThreadId` is refused as when sending. To a bot: the normal way of sending with trigger `follow_up`; a teaching session refuses. | Q:463-483 |
| T35-22 | To a group: same nonce → done. Group locked, not archived; the first member (by `createdAt`, then bot id) gets the message. Nothing runs: task and run `follow_up`. A run of the same person: steering message for it. A run of another person: steering message without a run, it waits for a run of its own. | Q:484-581 |

## Access

`resolve_thread_target` of the threads code decides; nothing here widens it.

## Transactions and order

Group → thread → message → run. Wake after the commit.

## Build steps

1. Reactions without a turn (T35-10, 11). 2. When a turn starts, as a pure function over the rows read. 3. The two small ones.

## Acceptance tests

Port `apps/api/src/routes/threads-react.test.ts`. Also: 1. Reaction twice with one nonce. 2. Reaction to an older message. 3. Two reactions within 30 s; the first run cancelled. 4. 👍 by another person than the one who was asked. 5. 👍 to an approval card: nothing is approved. 6. `skipImage` by another member of the group. 7. Follow-up while another person's run works. 8. A private chat of another member: 404.

## Traps

- A reaction is a message of a person, but it must never count as a typed answer to a card for approval or a secret.
- The emoji is compared without its skin tone only if the cited code does so; open it.

## Open points

None.
