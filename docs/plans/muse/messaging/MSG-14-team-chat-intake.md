# MSG-14 · Team chat: a channel message reaches the bot and starts its run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-2, MSG-5 (read recent messages), MSG-8 (routing), MSG-10, MSG-11 (files, F13, `cancel_in`), MSG-12 (routines) |
| Grade | **B** |
| Size | job `team_chat.engage`; about 1,200 new lines |
| Files you may create or edit | `crates/db/src/team_chat.rs`, `crates/core/src/team_chat.rs`, `bins/api/src/team_chat.rs`, `bins/worker/src/team_chat.rs`, `bins/api/tests/pg_team_chat.rs`, `bins/worker/tests/pg_team_chat.rs` |
| Shared lines | `crates/db/src/lib.rs`, `crates/core/src/lib.rs`, `bins/api/src/lib.rs`, `bins/worker/src/lib.rs`: one module line each · `app.rs`: the sink's `team_chat` part · worker `main.rs`: register `team_chat.engage` and the sweep in the reconciler tick |

**B** = `apps/api/src/messaging/team-chat-bridge.ts`, **T** = `packages/adapters/src/messaging/team-chat/team-chat.ts`, **M** = `packages/adapters/src/messaging/team-chat/team-chat-messaging.ts`.

## Scope
Messages from connected Slack workspaces (and the one workspace configured by the operator) with the bot that answers there: recording, the copy in the chat, earlier messages of a thread, files, the run, routines first, the backup job, the sweep.
Not in it: deciding on overheard messages (MSG-15; here they are recorded as `observed` and their job is written), the answer (MSG-16), the conversation's settings (MSG-26).

## Today in Rust
Nothing on PostgreSQL. `enrich_slack_team_room`, `slack_redelivery_keys` in `messaging_rest.rs`. MSG-10 `append_turn`, MSG-12 `deliver` with its `claim`.

## Tables
`external_conversations`: unique (`provider`, `workspaceId`, `externalKey`); `conversationId`, `displayName`, `participantNames`, `spaceId`, `botId`, `userId`. Its chat: `threads.externalConversationId`.
`external_messages`: unique (`externalConversationId`, `providerEventId`); `kind` direct, mention, ambient; `status` received, observed, deferred, running, delivered, ignored, cancelled, and old `queueing`; `runId` unique → `runs.id`; `threadMessageId` unique; `engagementReason`, `judgedAt`, `batchContext`. Content is not sealed there; the copy in `messages` is.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; map `RKZ01` to the outcome of B1, never to an internal error or a retry.
- `external_messages.runId` points at `runs`, `threadMessageId` at `messages`; both are unique and become empty when the target is deleted. So B15 links after `append_turn` has inserted message and run, in the same transaction. B16 also meets rows whose link was emptied this way.
- `external_conversations` cascades with bot and space, its messages with the conversation. `threads.externalConversationId` is unique: a second first message finds the thread instead of adding one. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| B1 | Space of the bot paused: drop, success. | `apps/api/src/messaging/team-chat-inbound.ts:26-29` |
| B2 | Mapping: text = content plus the media address on a new line if there are no files; nothing left and no files → treated as an ordinary event of MSG-10 or MSG-12. Kind: direct, else the event's, else mention if `@word` occurs, else ambient. `conversationKey` else thread id; workspace else platform; sender's name else id. | M:13-47 |
| B3 | Workspace differs from the connection's, or connection not available: failure. | B:76-79 |
| B4 | Conversation: create with its chat thread (space, person of the bot), or update `conversationId` always, name and participants only if given. Belongs to another bot or space: failure. The target bot must not be archived. | B:315-371 |
| B5 | Earlier messages: only for a mention or direct message inside a reply thread that is not the thread's first message, and whose thread is unknown (no row with that id or `replyThreadId`). At most 50 messages before this one, 1 s; a failure is logged and skipped. One request at a time per thread. | B:220-266, M:68-106 |
| B6 | They are stored as `ambient`, status `ignored`, reason `thread_history`, `judgedAt` now; existing rows untouched. Files together at most the attachment limit, newest first, 2 s in total. Each is copied into the chat. | B:269-313,375-388 |
| B7 | Record: status `deferred` (routine routing first), `observed` (ambient) or `received`. Existing row: kept, unless its reason is `thread_history`: then it becomes live (kind, status, reason and `judgedAt` cleared). Two at once: the second finds the first's. | B:82-87,117-158 |
| B8 | Job in the same transaction: `observed` → `team_chat.ambient` (MSG-15 J1). Else `team_chat.engage`, key `team_chat.engage:<id>`, due in 60 s, for `deferred` in 2 min. | B:160-175, T:33-40 |
| B9 | Copy in the chat if none yet: files as in MSG-11 but one try of 2 s, no shared budget, no reasons (`[file: <name> (unavailable)]`), nonce `teamchat-attachment:<id>:<index>`. Text = trimmed content and those lines, or `[file (unavailable)]` if empty. Role user, no author, no run, nonce `teamchat-transcript:<provider>:<event id>`. Then set `threadMessageId`. A pruned copy is not made again. | B:94-100,200-218, T:169-215 |
| B10 | The signal of MSG-10 D12 for direct and mention. "Answered": ignored, cancelled, or delivered with no unsent row under `external-message:<id>` and its `:failure`. | B:88-93,178-198 |
| B11 | Who may start routines: not a bot; direct: a linked, active person; a channel with a membership list: an approved member; otherwise a linked, active person. Others go straight to the agent. | `apps/api/src/messaging/messaging-routine-wakes.ts:144-182` |
| B12 | Routines of MSG-12 with the bridge's provider in the nonce and a claim: the message `deferred` → `ignored`, reason `message_routine_wake`, its job deleted, in the run's transaction. Claim lost: somebody else has it, done. | `apps/api/src/messaging/messaging-routine-wakes.ts:102-141` |
| B13 | No routine, or routing failed: agent. Ambient: `deferred` → `observed` with the ambient job, engage job deleted. Space being deleted: `ignored`, success. A routing failure still fails the delivery after that. | `apps/api/src/messaging/team-chat-inbound.ts:39-59`, T:306-331 |
| B14 | Agent run: only from the expected status. Text: the stored prompt of the batch if any, else `<Provider> message from <clean name>:`, empty line, content. Blocks: text, then files of the copied messages (all of the batch), the last ones up to the limit. | T:222-257 |
| B15 | `append_turn` with trigger `messaging`, nonce `teamchat:<provider>:<event id>`, parallel run, message linked to its run, and the claim: status → `running`, `runId`, engage job deleted. | T:258-303 |
| B16 | Space being deleted: `ignored`. History pruned: `ignored`, reason `history_pruned`. A repeated turn whose row is not linked: link it now. | T:283-302 |
| B17 | A wake message already in the chat under MSG-12 W7's nonce: `ignored`, reason `message_routine_wake`, no run. | T:228-236,628-648 |
| B18 | Job: the connection no longer active → `ignored` (from received, queueing, deferred). Make the copy if missing (files found by their nonces). Then by status: received and queueing → run; deferred → B13. | T:346-362,621-626 |
| B19 | Sweep in the reconciler: 100 rows per pass, not changed for 5 min, oldest first, continuing after the last one: `received`, `deferred`, `queueing` → engage job; `observed` → ambient job; `running` whose run ended → `messaging.reply:<run>`. A waiting job is left alone; one locked longer than those 5 min is replaced. | T:544-597 |

## Access
The bot, space and person come from the conversation's row or the connection, never from the message. The run acts for the person who connected the workspace; whether the writer is that person is decided by the tools (`team_chat_run_from_owner`, TOOL-1 context). Put that function into `crates/db/src/team_chat.rs` after `packages/db/src/messaging/messaging.ts:428-512`.

## Transactions and order
B7 with B8; B12 and B15 as claims inside the turn's transaction, after the thread lock. Files and platform questions before or after, never inside. Status changes are always conditional on the status read.

## Build steps
1. Mapping and prompts in core, with `sanitize_label` of MSG-3. 2. Repository: conversation, record, claims, sweep page. 3. Bridge in the API, two routes as one with the pending map for B5. 4. Job and sweep in the worker.

## Acceptance tests
API:
1. Mention in a new channel: conversation, chat, message copy, run, no waiting job. (B4, B7, B15)
2. `message` and `app_mention` of one post at the same moment: one row, one run. (B7)
3. Channel message without mention: `observed`, ambient job, no run. (B7, B8)
4. Mention inside an unknown thread: earlier messages present, none answered; second mention asks for nothing. (B5, B6)
5. A history message arrives live afterwards: becomes live once. (B7)
6. History request slow or failing: the mention is answered. (B5)
7. Linked sender with a matching routine: routine's run only; unlinked sender: agent only; bot sender: agent path. (B11, B12)
8. Routine and backup job at the same moment: one run. (B12, B18)
9. Channel moved to another bot: failure, nothing written. (B4)
10. Paused space; space deleted during the run's start. (B1, B16)
11. A member of the space who is not the conversation's person cannot read the thread through other routes (existing conversation rule; one check). 
Worker:
12. Process dies after recording: job answers once; after deciding a routine: no second run. (B17, B18)
13. Disconnected workspace: ignored. (B18)
14. Sweep: each of the five statuses, 250 rows in three passes, a job that is still running. (B19)

## Traps
- `provider` of conversations and nonces is the bridge's (`slack`), also where the event names another.
- `external_messages.runId` needs the `runs` row first (MSG-10 T6).
- The chat copy has no author: it must not count as a message of the connected person.

## Open points
- Reading a Slack thread's messages depends on the scopes the app was installed with; check with a test workspace.
