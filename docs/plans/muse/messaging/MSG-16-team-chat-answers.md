# MSG-16 · Team chat: posting the answer, questions and delegated answers

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-7 (call site, text functions), MSG-14 |
| Grade | **B** |
| Size | no procedure; about 600 new lines |
| Files you may create or edit | `bins/worker/src/messaging_delivery/team.rs`, `bins/worker/src/messaging_delivery/mirror.rs` (the call site), `bins/worker/tests/pg_team_chat_answers.rs` |
| Shared lines | `bins/worker/src/messaging_delivery.rs`: `mod team;` |

**D** = `packages/adapters/src/messaging/messaging-delivery.ts`.

## Scope
What a run that came from a channel writes back there. Not in it: the bot's own posts with its tools (MSG-17), sending (MSG-4, MSG-5).

## Today in Rust
MSG-7 leaves `record_team_chat(run)`. `extract_outbound_text`, `page_links_as_titles`, `linked_page_ids`, `product_text_lines`, `split_outbound_body` in `mirror.rs`. The silence text `NO_RESPONSE` is known to the final reply (TOOL-9).

## Tables
`external_messages`, `external_conversations`, `messages`, `runs`, `messaging_outbound` (kind `team`, `threadId` set, `identityId` null).

## What the database does itself
- `external_messages.runId` can be empty although a run answered: the key empties it when the run is deleted. Then there is nothing to pass on.
- `messaging_outbound.threadId` has no foreign key.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| A1 | Thread: `conversationId`, with `replyThreadId` as third part: unchanged if it already ends with it, else `<a>:<b>:<reply thread>`. | `packages/adapters/src/messaging/team-chat/team-chat-messaging.ts:49-66` |
| A2 | Reply = the run's last message with role `bot`, led by product cards from its earlier messages; pages shown anywhere in the run once each, newest card last. | `packages/adapters/src/messaging/team-chat/team-chat-delivery.ts:11-34` |
| A3 | Text: text blocks and product lines as sections with an empty line between; nothing → `<bot> completed the request without a written reply.`, or empty where silence is allowed. Page links as titles; then the cards of pages the text does not link. A reply that is only a page card counts as text. | D:759-784, `packages/core/src/messaging/messaging.prompt.ts:79-99` |
| A4 | Page link: web address of the page with its space. On a platform that shows Markdown as a link, else `<title> (<address>)`; none without a web address. | D:755-769 |
| A5 | Finished run: A3. Silence is allowed for ambient runs. Also if the bot already posted its answer with the broadcast tool (a sent row with handle under `team-chat-broadcast:<conversation>:<run>:`) and has no more to say. | D:586-609 |
| A6 | Failed or cancelled run: `<bot> could not complete that request. Open Rakazo for details.`; nothing for ambient. | D:610-612 |
| A7 | One transaction: message `running` → `delivered`; only the one who did it records rows. Key `external-message:<id>`, for A6 `external-message:<id>:failure`; parts `:2`, `:3`. `sourceMessageId` = reply, else the run's source. Empty text: only the status changes. | D:613-640 |
| A8 | Waiting run: each bot message with open questions once, key `external-message:<id>:ask:<message>`, text as MSG-7 R8 with the address `/app/c/<conversation>?…<space>` (`external_conversation_asks_path` in contracts). Only while the message is `running`; a helper run of it does not need that. | D:647-697 |
| A9 | Delegated run: go from its source message to the run of the message that one answers, up to 100 steps and never in a circle, until a run with an `external_messages` row. Its thread gets the reply (silence allowed), or after a failure `<bot> could not complete the delegated request. Open Rakazo for details.` Key `team-chat-run:<run>`. | D:703-753,786-813 |
| A10 | Before A9 records: if `runs` still has a column `teamChatMirroredAt`, lock the run; set → nothing to do; empty → set it. Look at the row as JSON so a database without the column works. | D:816-834 |
| A11 | A helper result of a channel run answers in the same thread as the run that asked. Order of the decision: own `external_messages` row, delegated, then MSG-7's direct and group cases. | D:83-216 |

## Access
System job. The thread comes from the stored conversation. Only text and links go out; approval details and secrets never (MSG-7 R8).

## Transactions and order
Message row → lane lock → rows. Lane by thread id as in MSG-4.

## Build steps
1. Pure functions A1 to A4. 2. `record_team_chat` with the order of A11. 3. Splitting through the platform's limits.

## Acceptance tests
`bins/worker/tests/pg_team_chat_answers.rs`:
1. Mention in a thread and in the channel: right thread id. (A1)
2. Text, only a page, only products, nothing. (A3)
3. Ambient run silent; ambient run failed: nothing posted, status delivered. (A5, A6)
4. Failure of a mention. (A6)
5. Job runs twice and in two workers: one answer. (A7)
6. Long reply: parts in order with keys. (A7)
7. Waiting run: question with link; answered, finished: question not repeated; question arriving after delivery: nothing. (A8)
8. Bot to bot to bot: last answer lands in the first thread; circle of messages ends. (A9)
9. Database with and without `teamChatMirroredAt`. (A10)
10. Broadcast already sent: a silent end adds nothing; a broadcast that was not sent: normal answer. (A5)

## Traps
- The status change happens also with empty text; otherwise the sweep finds the message again and again.

## Open points
None.
