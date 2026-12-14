# MEM-8 · Sending finished turns to the memory service, and removing them after a clear

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-4, MEM-5 (Honcho and Hindsight are the only services that learn from turns); TOOL-8 if it is merged: then the call in J1 goes into its finishing step instead of `dispatch.rs` |
| Grade | **B**: jobs, outside calls, a race with clearing a chat |
| Size | two jobs; about 900 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/memory/purge_cleared.rs`, `crates/db/src/memory_turns.rs`, `crates/db/src/memory_turns/{window,jobs}.rs`, `bins/worker/src/memory/{mod,retain,purge}.rs`, `bins/worker/src/space_hold.rs`, `bins/worker/tests/pg_memory_turns.rs`; edit `bins/worker/src/dispatch.rs` (J1 and registration) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod memory_turns;` · `crates/adapters/src/memory/mod.rs`: `pub mod purge_cleared;` · `bins/worker/src/lib.rs`: `mod memory; mod space_hold;` · `bins/worker/src/main.rs`: pass the live providers of MEM-4 to the registration |

## Scope

Jobs `memory.retain-turn` and `memory.purge-history`, and the function that a clear, a removed group and a deleted bot call to purge learned turns. Nothing of `threads/clear` itself.

## Today in Rust

No code sends a turn. `crates/adapters/src/memory_providers.rs` has `SemanticMemoryConversationTurn`, `retain_conversation`, `retained_conversation_settled`, `purge_history`. Jobs: `PgJobQueue::{enqueue, enqueue_after_claim, cancel}` (`crates/db/src/queue.rs`). Opening message blocks: `rakazo_db::content_read`. Text of blocks: `bins/worker/src/run_context/blocks.rs`.

## Tables

- `threads`: `"botId"`, `"groupId"`, `"spaceId"`, `"historyCompactionGeneration"` integer. A clear increases the generation.
- `messages`: `seq`, `role` (`user`, `bot`, `system`), `"botId"`, `"runId"`, `"authorUserId"`, `"clientNonce"`, sealed `blocks`.
- `steering_messages`: `"runId"`, `"claimedAt"`, `"messageId"`.
- `runs`: `"sourceMessageId"`, `"userId"`, `trigger`.

## Behaviour

CM = `/home/michel/projects/rakazo/packages/adapters/src/memory/conversation-memory.ts`, CC = `conversation-memory-cleanup.ts` beside it, BH = `runs/wakeups/background-job-handlers.ts`, BJ = `/home/michel/projects/rakazo/packages/adapter-kit/src/background-jobs.ts`.

### When and what

| Id | Rule | TS |
|---|---|---|
| J1 | After a run has completed, enqueue `memory.retain-turn` when: the effective provider can retain; the run is not a messaging channel run; trigger is `user`, `messaging`, `follow_up` or `bot_message`; it has a source message; the thread is this bot's direct chat or a group. A member's private chat never qualifies. A failure to enqueue is logged and changes nothing else. | CM 28-55; `runs/lifecycle/run-complete.ts:93-120` |
| J2 | Payload `{runId, messageIds?}`. `messageIds` = message ids of the run's claimed steering rows, read **before** completing the run, because completing deletes them. Key `memory.retain-turn:<run>`, 4 attempts. | CM 155-169; BJ 862-884 |
| J3 | The job ends without work when: the run or its source message id is gone; the thread is gone, in another space, or neither this bot's nor a group's; no provider that can retain; the source message is gone (cleared); the bot is gone. A provider that can retain without a connection identity is an error: "Conversation retention requires a stable connection identity." | CM 207-249 |
| J4 | Direct chat: the source message (role `user`), the steering messages of J2 (role `user`, source excluded), this run's bot messages. | CM 222-242, 264-272 |
| J5 | Excluded replies: nonce starting with `partial-reply:` or `user-progress:`. | CM 251-256; `packages/db/src/threads/messages.ts:356-358`; `runs/lifecycle/user-progress.ts:88` |
| J6 | Group: the run must have a kept reply, else no turn. Window: after this bot's previous conversational reply before the source message (own run excluded, J5 excluded) through this run's last kept reply; newest 200: user messages, other bots' conversational messages, this run's replies. Other bots count as role `user` with their current name, or `another assistant`. | CM 258-263, 508-595 |
| J7 | Text of a message: a `bot_message_received` block gives its trimmed text with `fromBotName` as speaker. Otherwise the last `peerReply` of a `steps` block, else the ordinary text of the blocks. Step ids, page ids, approval drafts and secret cards are no text. | CM 130-149; `runs/assembly/run-replies.prompt.ts` `messageBlocksText` |
| J8 | Each message at most 8,000 UTF-16 units, cut on a whole character, with ` […]` after a cut. Empty ones go. | CM 62-63, 77-84, 92-101 |
| J9 | Budget 32,000 units and 200 messages. Replies first: newest first, at most half of each; stop at the first one that does not fit. Then user messages newest first with what is left of both. | CM 102-125 |
| J10 | When the selected human messages and the run's source have more than one author, every human message carries its author's name, or `another person`. With one author no name is set. | CM 274-294 |
| J11 | Ordered by `seq`; neighbours with the same role, speaker and identity are joined by a blank line and take the later time. Identity: `bot:<id>` or `user:<id>`. Without both a user and an assistant turn: no work. | CM 295-334 |
| J12 | Request: bot id, bot name or `the assistant`, author name or `the user`, effective memory scope, thread, `group` or `direct`, generation, run id, turns. Operation id `memory.retain-turn:<run>`. | CM 350-363, 453-464 |

### Sending and settling

| Id | Rule | TS |
|---|---|---|
| J13 | Before sending, a recovery job is stored: same task, key `memory.retain-turn:<run>:recover`, due in 5 s, payload with `pending {generation, connectionIdentity, source {spaceId, userId, botId, threadId}, unconfirmed: true, checks: 0}`. If it cannot be stored, nothing is sent. | CM 335-349; BJ 857-883 |
| J14 | The service refuses the account: warning `memory.account_refused` with operation `retain`, end, recovery job stays. Any other failure: error, the queue retries the job. | CM 364-370; `memory/memory-failures.ts:9-11` |
| J15 | Success with a pending token: follow-up job with the token. Success without one: J18 at once; its failure becomes a follow-up job without token. Both cases store a follow-up job. | CM 371-381 |
| J16 | Follow-up job: key `memory.retain-turn:<run>:settle`, `checks: 0`, due in 5 s × 2^checks, at most 10 min. Once stored, the `:recover` job is cancelled. | BH 101-107, 571-587 |
| J17 | A run of the follow-up: never rebuild the turn. `unconfirmed` and the conversation still current: not settled, nothing is contacted. The space's connection has another identity or is gone: settled, with a warning. With a token: ask the service; not yet: not settled. Then J18. Settled, except that `unconfirmed` never settles. | CM 390-415, 437-449 |
| J18 | Purge when the conversation is no longer current: the thread is gone, its generation differs, or (group) the bot is gone. `purge_history` with exactly the sent generation. A failure counts as not settled. | CM 470-502 |
| J19 | Not settled or failed: again with `checks + 1`. At 150: warning, one last J18 whose failure is only logged, end. | BH 547-570; CM 422-435 |
| J20 | The tenant of a follow-up is `pending.source`; the run row may be gone. | BH 528-531 |
| J21 | A paused space holds the job for 10 minutes without using an attempt. `memory.purge-history` is not held. | BH 99, 183-191, 524-528 |

### Purge after a clear

| Id | Rule | TS |
|---|---|---|
| J22 | `purge_cleared_conversation(target, generation)`; generation = the value **before** the clear. Generations `[max(0, g-1), g]`, without a repeat. Targets: `Bot{bot, thread}`, `GroupMember{bot, thread}`, `Group{member bots, thread}`. | CC 13-24, 58-64 |
| J23 | `GroupMember` and `Group` only for services that purge by thread. `Group`: current members plus every bot with a run in the thread. | CC 30-57 |
| J24 | Failure: logged; with a connection identity a job `memory.purge-history` with that request, space, user and identity, 12 attempts, key `memory.purge-history:` + compact JSON `[space, bot, thread, generations, identity]`. Without identity no retry. Never an error to the caller. | CC 65-91; BJ 768-777 |
| J25 | The job does nothing when the space's connection has another identity. | CC 95-113 |

## Access

Jobs read as tenant: `Tenant::begin` is for members; here set the space and user of J20 or of the run and check `threads."spaceId"`. A run of a former member may still be settled.

## Transactions and order

- J2's read happens before the completing transaction, the enqueue after its commit.
- No transaction is open during a call to the service.
- A job that stores its own successor under its own key uses `enqueue_after_claim`; `enqueue` would be ignored while the row is claimed.
- J21: `space_hold.rs`: `hold_if_paused(pool, &ClaimedJob, space_id) -> Option<HandlerOutcome>` gives the attempt back (`UPDATE public.rakazo_jobs SET attempts = GREATEST(attempts - 1, 0) WHERE id = $1 AND locked_by = $2`) and returns `Retry{delay_secs: 600}`. MEM-10, MEM-12 and the routine packages use it.

## Build steps

1. `window.rs`: J6-J11 as pure functions over opened rows. 2. `jobs.rs`: payload structs and the three keys. 3. `memory_turns.rs`: reads. 4. Worker handlers. 5. J1 in the completed branch, only on PostgreSQL. 6. `purge_cleared.rs`: `purge_cleared_conversation` takes the provider, the thread's bot ids and a closure that stores the retry job, so that API and worker can both call it.

## Acceptance tests

Fake provider with a script; names after `conversation-memory.test.ts` and `.postgres.test.ts`.

1. J1 for each trigger, messaging channel run, private chat, scripted provider without retention.
2. Direct: source, two steering messages, two replies, one partial and one progress reply (left out).
3. Group: window after the previous reply; other bot's name; deleted bot; no kept reply; a second person is named.
4. J8 and J9: 8,001 units, a surrogate pair at the limit, long replies against many user messages, 201 messages.
5. The sealed blocks of a TS fixture open; a row that does not open fails the job without sending a part.
6. The recovery job exists when the fake receives the call; if storing it fails, the fake is never called.
7. Token, then settled after two checks; delays 5 s, 10 s, capped at 600 s; at 150 checks it ends.
8. Clear during sending: the purge carries the old generation, the new chat's turn is sent with the new one.
9. Process ends after sending: the recovery job does nothing while the chat exists, and purges after a clear, also when the run row is gone.
10. Connection replaced between sending and settling: no call to the new service.
11. Account refused: one attempt. Server error: 4 attempts with the same operation id.
12. Paused space: 12 holds use no attempt; after resume it runs.
13. Purge: bot, group with a former member bot, group on a service without purge by thread (no call); failure creates one job; the same failure again does not create a second one.

## Traps

- Reading the steering rows after completion gives an empty list and no error.
- `generations` of J18 has one entry, that of J22 has two.
- The operation id must not contain an attempt number: the service uses it to ignore a repeat.

## Open points

`threads/clear`, removing a group and deleting a bot for good must call J22 after their commit. They belong to other areas (README, "Handed over").
