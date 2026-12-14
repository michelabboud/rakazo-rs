# MSG-18 · Mailbox: reading, state and labels

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 or MEM-1 (`space_changes::publish`), T3 (allow list) |
| Grade | **A** |
| Size | 8 procedures; about 900 new lines |
| Files you may create or edit | `crates/db/src/bot_mail.rs`, `crates/core/src/search_match.rs`, `bins/api/src/mail_pg.rs`, `bins/api/src/rpc_mail2.rs` (branch to the PostgreSQL path only), `bins/api/tests/pg_mail.rs` |
| Shared lines | `crates/db/src/lib.rs`, `crates/core/src/lib.rs`, `bins/api/src/lib.rs`: one module line each · `bins/api/src/pg_procedures.rs`: the eight names |

**B** = `packages/adapters/src/providers/mail/bot/bot-mail-provider.ts`.

## Scope
`mail/mailboxes`, `mail/threads`, `mail/thread`, `mail/setThreadState`, `mail/labels/{list,create,delete,setOnThread}`. Not in it: `mail/send` and the bot's email tools (MSG-19), receiving (MSG-20), claiming an address (works: `rpc_bots2.rs`, `PgBots2Store`).

## Today in Rust
`rpc_mail2.rs` (handlers from 1189, routers 2253-2343) answers from the seeded store: keep its input parsing and response shapes, replace the data. `rakazo_auth::content_crypto::{open_text, query_search_tokens, SearchTokenDomain::Prefix}`, `content_read.rs::open_text`, `space_keys.rs`. `rakazo_core` has no literal search match yet.

## Tables
`bot_email_messages`: sealed `fromAddress`, `fromName`, `subject`, `text`; plain `to`, `cc`, `messageId`, `references`, `attachments`, dates; `searchTokens` (domain prefix); `threadId` may be null; unique (`botId`, `key`). `email_labels`: unique (`botId`, `name`). `bot_email_message_labels`: key (`messageId`, `labelId`), `runId`. `bot_email_addresses`: `name`, `botId`. Rows may also be unsealed (written before encryption): both must read.

## What the database does itself
- `bot_email_message_labels` cascades with its message and with its label: deleting either removes the link rows, the code does not.
- The label name's uniqueness decides L13's `CONFLICT`, also for two creations at once.
- `bot_email_messages.key` must be set. A deleted bot leaves its address row with an empty `botId`.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| L1 | Every procedure needs the deployment lab `mail` or the person's own lab `mail`, else `FORBIDDEN` `Mail is not enabled for this account`. | `apps/api/src/routes/context.ts:754-760` |
| L2 | A mailbox is a bot of the caller (creator) in the caller's space, not archived; its id is the bot id. Otherwise `NOT_FOUND` `Mailbox not found`. Being a member of the space is not enough. | B:445-467 |
| L3 | `mailboxes`: such bots with an address; pinned first, then by name. Address `<name>@<domain>`, only the name without a configured domain. `provider` `bot`; name, colour, avatar set. Unread = received, not read, not archived. | B:469-514 |
| L4 | Thread of a message = `threadId`, else its own id. A thread id is only unique within its mailbox. | B:130-135, `packages/adapters/src/providers/mail/bot/bot-mail-threading.ts:8` |
| L5 | `threads` input: folder `inbox` by default; search trimmed to 200; limit 1 to 100, 50 by default. Without mailbox: all of L3. | `packages/contracts/src/artifacts/mail.ts:88-95`, B:516-527 |
| L6 | Without search: threads by their newest message, newest first, up to the limit. Filter: label if given (then the folder does not count); inbox = a received message not archived; unread = received, unread, not archived; sent = a sent message; archived = all messages archived. | B:563-590 |
| L7 | With search: newest 500 matching messages; every thread once; then L6's filter on the whole threads, then the limit. | B:531-562,593-630 |
| L8 | Search condition per key of the space: all tokens of the query present; or one of the four fields contains the text, ignoring case (unsealed rows; `%`, `_` and `\` literally). A query without tokens reads the newest 500. After opening, a row stays only if one of the four fields contains the trimmed query, both in lower case. | B:71-96, `packages/core/src/primitives/search.ts:75-92` |
| L9 | Summary: messages by time, then id. Subject of the first, else of the last. Snippet: first 160 characters of the last text, white space as single spaces, trimmed. Sender, id and time of the last. Participants: name, else address, each once. `unread`, `archived`, `hasSent`, `hasAttachments`, all label ids. Sorted newest first. | B:121-189 |
| L10 | `thread`: all messages in order, subject of the first, its labels by name. None: `NOT_FOUND` `Thread not found`. | B:633-702, `apps/api/src/routes/mail.ts:35-39` |
| L11 | Attachments are parsed leniently: what cannot be read becomes an empty list with a logged warning, never an error. | `packages/db/src/bots/bot-email-attachments.ts:4-34` |
| L12 | `setThreadState`: read or archived must be given (`Specify read or archived`). `throughMessageId` limits it to messages up to that one (time, then id); not in the thread: `NOT_FOUND` `Message not found in thread`. Read sets `readAt` where empty; unread clears it on received messages only; archived sets or clears on all. Answer `{threadId, updated}` with the larger of the two counts. An unknown thread changes nothing and answers 0. | B:704-766, contract 108-118 |
| L13 | Labels by name. Create: name trimmed, 1 to 60 characters (`Label name must be between 1 and 60 characters`), colour trimmed to 32 or null; taken: `CONFLICT` `A label with that name already exists`. Delete: `NOT_FOUND` `Label not found`; answer `{ok: true}`. | B:797-856 |
| L14 | `setOnThread`: at most 50 ids, each once; one unknown: `BAD_REQUEST` `One or more labels do not belong to this mailbox`. Transaction: messages of the thread locked in id order; none: `NOT_FOUND` `Thread not found`; all links replaced, `runId` null. Answer: the labels by name. | B:858-921 |
| L15 | After each successful change: space change `mail`. A failed publish is logged only. | `apps/api/src/routes/mail.ts:15-68` |

## Access
L1, then L2 as part of every query (`bots.userId`, `bots.spaceId`, `archivedAt IS NULL`), also where the bot was already checked.

## Transactions and order
L14 one transaction. L12: both updates in one transaction (TS does not; same result).

## Build steps
1. `search_match.rs` with the cases of the TS test. 2. `bot_mail.rs`: rows, opening, grouping as a pure function. 3. Queries. 4. Handlers and the branch in `rpc_mail2.rs`.

## Acceptance tests
`bins/api/tests/pg_mail.rs`, with sealed and one unsealed row:
1. Lab off; on for the person; on for the deployment. (L1)
2. Colleague in the same space, archived bot, other space: not found. (L2)
3. Order, address with and without domain, unread count. (L3)
4. Four folders and a label over threads mixed of sent, read and archived messages. (L6)
5. Same thread id in two mailboxes stays two threads. (L4)
6. Search: word in a sealed text, part of a word, two words, upper case, `50%`, text only in an old unsealed row; token match without text match is dropped. (L8)
7. Search finds 3 threads, limit 2, folder sent. (L7)
8. Summary fields, thread with null `threadId`. (L9, L10)
9. Damaged attachments. (L11)
10. Read through the second of three; unread leaves sent messages; archive and back; unknown message. (L12)
11. Labels: duplicate, 61 characters, foreign label, replace, remove all, two replacements at once. (L13, L14)
12. Event on every change, none on a refused one. (L15)

## Traps
- A label filter ignores the folder on purpose.
- Tokens are made per key: a space with two keys needs both token sets.

## Open points
None.
