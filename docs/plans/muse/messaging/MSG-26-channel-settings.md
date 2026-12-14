# MSG-26 · A channel's settings, and answering its questions in the app

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing for `updatePolicy`, `botChoices`; `answer` on the card answers of the tools area (the function behind `threads/answer`) |
| Grade | **C** (who decides when a bot acts with a person's connection). Cases 1 to 4 written by Ari or Opus before the run |
| Size | 4 procedures and one list; about 550 new lines |
| Files you may create or edit | `crates/db/src/external_conversations.rs`, `bins/api/src/external_conversations_pg.rs`, `bins/api/src/rpc_misc2.rs` (four dispatch arms), `bins/api/tests/pg_external_conversations.rs` |
| Shared lines | `crates/db/src/lib.rs` and `bins/api/src/lib.rs`: one module line each · `pg_procedures.rs`: the four names |

**X** = `packages/db/src/spaces/external-conversations.ts`.

## Scope
`externalConversations/{updatePolicy,botChoices,asks,answer}` and the function `list_for_spaces` that the space list (organisations area) shows. Not in it: using the settings (MSG-15).

## Today in Rust
`bins/api/src/rpc_misc2.rs` has `ext_update_policy`, `ext_bot_choices`, `ext_answer` on the seeded store; `asks` is in the registry fill. Contract types and checks: `crates/contracts/src/threads_external.rs`. Reuse the input parsing.

## Tables
`external_conversations`, `bots`, `messaging_installations`, `threads` (`externalConversationId`), `messages`, `runs`, `external_messages`, `thread_reads`.

## What the database does itself
- An outside conversation's thread has only `externalConversationId` as its owner (`threads_owner_chk`). `thread_reads` needs a membership of the same space. Conversation and messages go with their bot by cascade. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| E1 | All four: the conversation is in the actor's space and its `userId` is the actor. Otherwise not found. Other members see it in their list, but change nothing and answer nothing. | X:106-123,134-136 |
| E2 | `updatePolicy`: with `previousPolicy` all three stored values must equal it (JSON compared as JSON). If not, but the conversation exists: CONFLICT `This conversation changed. Reload its settings.` Returns the policy given. | X:127-162 |
| E3 | With `botId`: one of `botChoices`, else not found. Set in the same statement. | X:137-140,150 |
| E4 | `botChoices`: only if the channel came through a workspace this person connected in this space and `externalKey` begins with `<installation id>:`; their own, not archived bots of the space by name, then id. Else an empty list. | X:165-199 |
| E5 | `asks`: title = display name, else the bot's name; messages with role `bot` that contain an unanswered question, of runs in `waiting_input` in this thread, and of background helper runs started from a message of this thread; by `seq`. | `apps/api/src/routes/threads.ts:809-815`, `apps/api/src/threads/thread-message-pages.ts:122-145` |
| E6 | `answer`: the same function as `threads/answer`, with this thread. | `apps/api/src/routes/threads.ts:157,816-822` |
| E7 | After `updatePolicy`: the roster signal of this space (ORG-1 rule S5). | `apps/api/src/bots/roster-procedures.ts:52` |
| E8 | List: conversations of the given spaces with a thread and a bot that is not archived, newest change first, then id; preview and unread as for other chats; `automatedSenders` = different senders among the last 100 bot messages. The name is that of the OLDEST of these rows for a sender, its place that of the newest. | X:19-103 |

## Access
E1 in the SQL of every statement. A former member has no actor in the space; a deactivated person no session.

## Transactions and order
`updatePolicy` is one conditional update; with `botId` the choice is checked in the same transaction, and the bot row is read `FOR SHARE`.

## Build steps
1. Repository with E1 as one macro for the condition. 2. Four handlers. 3. `list_for_spaces`, for the caller to wire. If ORG-1 is not on main, leave a named call `signal_roster` that does nothing and say so.

## Acceptance tests
`bins/api/tests/pg_external_conversations.rs`:
1. Owner reads and writes; another member of the space, an admin, a person of another space: not found for all four, nothing changed. (E1)
2. Former member; signed out. (E1)
3. `botId` of another person, archived, of another space. (E3, E4)
4. Workspace connected by another person; the operator's own workspace: empty choices. (E4)
5. Previous policy equal with another key order, different, conversation missing. (E2)
6. Limits: 51 policies, rollup without hours, 721 hours, 4,001 characters of rules.
7. Two changes at once with the same previous policy: one wins. (E2)
8. Questions: waiting, answered, helper's, of another thread. (E5)
9. List: archived bot missing; sender renamed. (E8)

## Traps
- `teamChatAmbientEnabled: null` means "as the bot"; do not store false.

## Open points
- If the card answers are not on main, build three procedures and leave `externalConversations/answer` out of `pg_procedures.rs`.
