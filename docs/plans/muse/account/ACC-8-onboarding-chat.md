# ACC-8 · The first chat: the first bot, its greeting, the focus choice and the app cards

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1; ACC-3 (`ModelSummary`); CON-2 (`follow_up_runs.rs`). The app catalog of the connections plan for rule C4 and A4 (see Open points) |
| Grade | **B** (several writers on one thread; starts runs) |
| Size | 6 procedures; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/core/src/app_connect.rs`, `crates/core/src/bot_intro.rs`, `crates/db/src/chat_blocks.rs`, `crates/db/src/onboarding_chat.rs`, `bins/api/src/first_bot.rs`, `bins/api/src/rpc_onboarding_pg.rs`, `bins/api/tests/pg_onboarding_chat_acceptance.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod app_connect; pub mod bot_intro;` · `crates/db/src/lib.rs`: `pub mod chat_blocks; pub mod onboarding_chat;` · `bins/api/src/lib.rs`: `mod first_bot; mod rpc_onboarding_pg;` · `rpc_account_pg.rs` `dispatch`: the six procedures · `pg_procedures.rs`: the same six |

## Scope

`/rpc/onboarding/firstBot`, `/rpc/onboarding/start`, `/rpc/onboarding/promptFocus`, `/rpc/onboarding/choose`, `/rpc/onboarding/dismissFocus`, `/rpc/onboarding/appConnected`. The greeting run of a new bot (`introduce_bot`), which bot creation uses as well.

Not in it: `onboarding/checklist` and `onboarding/signupSurvey` (ACC-9), creating a bot (exists: `PgStore::create_bot`), running the greeting (worker), connecting an app, the procedure that lists apps (connections plan), the card of an MCP server (CON-2).

## Today in Rust

- In memory: `bins/api/src/rpc_account.rs` 1052 (`FOCUS_OPTIONS`), 1692 (`onboarding_choose`), 1760-1796 (first bot), dispatch 2278-2360. Reuse `FOCUS_OPTIONS` (make it `pub(crate)`); compare its texts with C1 first.
- `bins/api/src/store_pg.rs:1422` `create_bot` takes a spawn key; 736 `INSERT_MESSAGE_SQL`; about 3222 the insert of a `thread_events` row. Follow these for sealing (`ensure_current_key`, 1007) and for the sequence numbers.
- `crates/db/src/follow_up_runs.rs` `queue_follow_up_run` (CON-2).
- No Rust code writes a changed block back into a message for a person, builds an app card, or starts a greeting.

## Tables

- `threads`: `id`, `spaceId`, `botId`, `groupId`, `memberBotId`, `memberUserId`, message and event counters as `store_pg.rs` uses them.
- `messages`: `id`, `threadId`, `seq`, `role`, `blocks` (sealed JSON), `botId`, `runId`, `authorUserId`, `createdAt`.
- `thread_events` (sealed payload), `tasks` (sealed prompt), `runs` (`trigger`, `status`, `clientNonce`, `sourceMessageId`, `taskId`, `userId`).
- `bots`: `spawnKey`, `name`, `archivedAt`, `createdAt`, `disabledBuiltinTools`; `chat_groups`, `bot_deletions`: `spaceId`. `spaces`: `isDefault`, `createdByUserId`, `name`. `space_members`. `signup_surveys`: `use`, `teamSize`, `reason`. `connections` and `mcp_servers`: read only.

## Behaviour

TS: **O** = `apps/api/src/account/onboarding.ts`, **F** = `apps/api/src/account/first-bot.ts`, **I** = `apps/api/src/bots/bot-intro.ts`, **P** = `apps/api/src/bots/hidden-turns.prompt.ts`, **R** = `apps/api/src/routes/onboarding.ts`, **K** = `packages/core/src/integrations/app-connect.ts`.

**First bot**

| Id | Rule | TS |
|---|---|---|
| F1 | `firstBot` answers `{botId}` (or null). Found: a not archived bot of this space with the first-bot spawn key, oldest first; without one, the oldest named exactly `Chief`. A bot that is found gets no greeting and no card. | F:47-61 |
| F2 | Not found: create only when the person has no chat history. History = any row in `bots` (archived too), `chat_groups` or `bot_deletions` in this space or in any space that the person created and is still a member of. This one read runs in the system context and reads ids only. | F:89-113 |
| F3 | Created with name `Chief`, empty description and instructions, `notifyOnFinish` true, the hex value of the colour `orange`, and the spawn key. Two calls at once give one bot (the spawn key is unique). | F:63-74 |
| F4 | The space's owner does not let members create bots: no bot, no error. Any other error is the caller's error. | F:75-79 |
| F5 | After the create: first the greeting (G1-G5), then the focus card (Q1-Q3). Each failure is logged (`first bot intro run`, `first bot focus prompt`) and changes nothing else. | F:80-86 |
| F6 | Nothing found and nothing created: look once more (another device may have made it), then null. | F:39-44 |

**Greeting run** `introduce_bot(pg, actor, bot)`

| Id | Rule | TS |
|---|---|---|
| G1 | Nothing happens when the bot has no own chat, when `AGENT_RUNTIME` is `scripted`, or when the account has no usable model. | I:15-21 |
| G2 | The prompt is `botIntroPrompt` word for word: person's display name, name of the space only when it is not a default space, the tools the bot lacks. | I:39-44; P:24-60 |
| G3 | The answers of the signup survey go in only for the first bot in a default space that this person created. The reason is trimmed and cut to 300 characters and written as a JSON string. | I:30-38; P:9-21 |
| G4 | One transaction: thread `FOR UPDATE`; when the bot has any run, nothing; else a task (`queued`, sealed prompt) and a run (`queued`, trigger `created`). | I:45-71 |
| G5 | After the commit the run is woken through the queue as every other run. | I:72 |

**Focus card**

| Id | Rule | TS |
|---|---|---|
| S1 | `start`: `{ok:true, firstBot}`; true when this bot is the oldest not archived bot of the space (creation time, then id). Writes nothing. | O:142-154; R:77-80 |
| Q1 | `promptFocus`: one transaction, thread `FOR UPDATE`. Nothing is posted when the chat has a message of a person, a message with a `choice` or `ask` block (answered or not), or a run with trigger `created` whose status is not `failed` or `cancelled`. | O:179-199 |
| Q2 | Otherwise a bot message with one `choice` block: question `What do you want me on first?`, options `{id, letter, label}` from the four focus options. It does not make the chat unread. | O:171-178, 200-212 |
| Q3 | Answer always `{ok:true}`. | R:81-84 |
| C1 | `choose {botId, optionId}`: an unknown option is the 404 of an unknown id, before anything is read. | O:271-272 |
| C2 | The oldest message with an unanswered `choice` block gets `answerId` = the option; event `thread.message.updated` with `{messageId, role:"bot", blocks}`. No such message: `{ok:true}` and nothing more. In this message every `choice` block gets the answer. | O:219-249, 276-279 |
| C3 | Then a message: `Got it. <Summary>. I’ll see what’s already connected so I don’t make you set something up twice.` with the option's summary, first letter upper case. Not unread. | O:283-293 |
| C4 | Then the apps of the option are looked up in the catalogs of all connected-app providers, asked at the same time, 15 s in all; a provider that fails or is too slow is left out. Each found app gives a card, in the order of the option. | O:107-137, 295-299 |
| C5 | No card: one message `What would you like to work on first?`. | O:300-303 |
| C6 | Cards: three messages in this order: `<names> are a good place to start. Connect them here and I’ll use what you already have.`; the cards as blocks of one message; `Hit those <one|two|three> and I’ll start pulling the picture.` Names: one alone; else all but the last joined with `, `, then `, and ` and the last. Each message is its own transaction with its own event and makes the chat unread. | O:304-320 |
| C7 | The apostrophes are U+2019. No model is called, the bot is not renamed. | O:29-33, 281-282 |
| D1 | `dismissFocus`: as C2 with `answerId` = `_dismissed`, and only `choice` blocks without an answer change. Nothing is posted. | O:140, 251-263 |
| N1 | `choose` and `dismissFocus` hand the product event `onboarding_opener_answered` to `analytics` (`opener: "focus_choice"`, `method` `option` with `optionId`, or `dismissed`), only when this call answered the card. Until ACC-9 is there the call is left out. | R:85-112 |

**App card** (`crates/core/src/app_connect.rs`, pure)

| Id | Rule | TS |
|---|---|---|
| K1 | `match_app_catalog`: trimmed, lower case; the first entry whose slug or name is equal; else the first whose slug is the same featured provider under another name. | K:70-77 |
| K2 | `app_connect_card`: description from the table of six; else the catalog's with white space collapsed, and over 200 UTF-16 units cut to 199, trimmed at the end, plus `…`. `status` `connected` or `pending`. | K:61-68, 89-109 |
| K3 | `connected_app_block`: only a block of kind `app_connect` with the same connector (an absent one means the default connector) and the same provider (any case, or the same featured provider) that is not yet `connected` changes. | K:112-137 |

**`appConnected {botId, provider, connectorId?, threadId?, messageId?, organizationConnectionId?}`**

| Id | Rule | TS |
|---|---|---|
| A1 | A given `threadId` must be visible to the caller (the conversation check that `threads/*` uses); the bot needs its own chat with the caller. | R:113-114; O:334 |
| A2 | `threadId` other than the bot's chat: it must be a group chat of this space that the caller can open and the bot must be one of its members, else 404. Then all member bots count. | O:337-346 |
| A3 | Connector `MCP_PRESET_CONNECTOR_ID`: the preset of the provider must exist and be connected for this person, else `{ok:true}` and nothing is written. | O:350-354 |
| A4 | Other connector (absent = the server's default): its catalog is asked (15 s) for this provider. Own connection: the entry must say connected. With `organizationConnectionId`: a `connections` row with that id in the organisation of the space, this connector, this provider in any case, status `connected`. Not so: `{ok:true}`, nothing is written. An error of the catalog is the call's error. | O:355-388 |
| A5 | One transaction, thread `FOR UPDATE`. Read: the first 100 messages, the latest 200 and the one of `messageId`; each once; newest `seq` first. | O:389-412 |
| A6 | A message counts when its bot is one of A2's bots (absent = this bot) and, when it has a run, that run belongs to this person, space, thread and bot and the bot is not archived. | O:413-441 |
| A7 | In it, the blocks change by K3, but an app card with another `organizationConnectionId` than the one of this call (absent = none) stays. | O:442-452 |
| A8 | The message named by `messageId`, changed, asked by this bot and with a run of the caller = a confirmed request. Without one only this bot's messages are written and no run starts. | O:454-462 |
| A9 | With one: for the newest changed message with a run, per bot, a follow-up run starts when that run's trigger is `user` or `follow_up` and its status is not `cancelled` or `failed`. Prompt `appConnectedPrompt(name)`; trigger `follow_up`; `clientNonce` `app-connected:<message id>`; `sourceMessageId` = the run's source message when the caller wrote it in this thread. | O:463-489; P:70-72 |
| A10 | Each changed message is saved and gets its `thread.message.updated`. After the commit: one notify for each event (a failure is logged), then each follow-up run is woken. | O:490-505 |

## Access

Signed in, in the space of the session. All six act on the caller's own chat with the bot (a private chat of another member is never used: take the thread through the function `threads/send` uses). A bot of another space, an archived bot and an unknown bot give the same 404.

## Transactions and order

- Thread row first, always; then messages; then task, run; then events. Notify and wake only after the commit.
- `choose`: the answer commits before the catalog is asked. A process that stops in between leaves an answered card without app cards; TS does the same.

## Build steps

1. `app_connect.rs` and `bot_intro.rs` with unit tests; texts compared with fixtures copied from TS.
2. `chat_blocks.rs`: `change_blocks(stored: &Value, change) -> Option<Changed{stored, blocks}>`: entries without a text `kind` are written back as they are and left out of `blocks` (`packages/db/src/threads/message-blocks.ts:76-95`); `post_in(tx, ring, target, role, mark_unread, blocks) -> Posted`; `write_changed_in`. When TOOL-2 or CON-2 is in main and has such a function without a run, use that one and report it.
3. `onboarding_chat.rs` with the transactions, then `first_bot.rs`, then the thin handlers.
4. Model question of G1: `ModelSummary` (ACC-3). Catalog of C4 and A4: `pub(crate) trait AppCatalogs { async fn all(&self, actor, bot) -> Vec<Entry>; async fn one(&self, actor, bot, connector, provider) -> Result<Vec<Entry>, _>; fn default_connector(&self) -> &str; }`. The default implementation has no provider: C5 then applies and A4 ends without a write.

## Acceptance tests

1. New account: `firstBot` creates `Chief`, twice at the same time: one bot, one opener. Again after a restart: same id. (F1, F3, F6)
2. Person with an archived bot in another own space: null. A person invited to a full space, without an own chat: gets one. Creation locked by the owner: null with 200. (F2, F4)
3. With a model: one queued run `created`, sealed prompt, no focus card. Without a model: focus card, no run. (G1, G4, Q1)
4. Prompt in a default space with survey, in a team space without it. (G3)
5. `promptFocus` twice at once: one card. After a message of the person: none. The chat stays read. (Q1, Q2)
6. `choose` with three fake apps: literal texts and order of the four messages; events in the same order; one app gives `one`. A second `choose`: nothing. Catalog that never answers: C5 after the time limit (injected, short). (C2-C6)
7. `choose` with an unknown option: 404, card untouched. `dismissFocus`: `_dismissed`, no message. (C1, D1)
8. `appConnected` for a card of this chat with a finished run: card `connected`, one follow-up run with the nonce; a second call: nothing new. (A7-A10)
9. Two cards in one message, connected at the same moment: both are connected at the end. (A5)
10. Card of a shared connection and own connection: only the matching one changes. Group chat with two bots. Cancelled run: no follow-up. (A2, A7, A9)
11. A block of an unknown kind and a list entry without `kind` in the same message are still there byte for byte. (step 2)
12. Another member's private chat as `threadId`: 404; signed out: 401. (A1)

## Traps

- `promptFocus` looks at **all** messages, not only the latest page.
- `recent.find` picks the oldest open card by `createdAt`, not by `seq`.
- Blocks are stored sealed; the event carries the same blocks, sealed for its own row.

## Open points

- No plan seen so far delivers the app catalogs of the managed providers. Until then A4 and C4 run with the empty implementation; the coordinator names the package that replaces it.
- Bot creation (bots lane) should call `introduce_bot` after a create without spawn key; the call is one line there.
