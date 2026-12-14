# TOOL-23 · Helpers that work in the background (`run_subagent`)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, 3, 5, 8, 11, 13, 14, 39; ORG-15 (stop of a helper calls `return_outcome`); the model package for a chosen model |
| Grade | B |
| Size | 1 bot tool, 1 sweep · about 1,050 new lines without tests |
| Files you may create or edit | new: `crates/db/src/helpers.rs`, `crates/core/src/runs/helper_text.rs`, `bins/worker/src/run_tools/helper.rs`, `bins/worker/src/helper_outcome.rs`, `bins/worker/src/sweeps/helpers.rs`, `bins/worker/tests/pg_helpers.rs`; edit: the after-commit hook of TOOL-8 |
| Shared lines | one line in `bins/worker/src/run_tools/mod.rs`, one in `bins/worker/src/sweeps/mod.rs` (areas blocks), module lines in core and db |

## Scope

Starting a helper, its limits, its card, the return of its result as a new turn, repairing a lost return. Where a helper's questions appear: TOOL-11 (the chat that shows the card).

## Today in Rust

Contracts know the block `subagent` and the triggers. The worker has no helper. `bins/api` stop of a helper: ORG-15.

## Tables

`runs` (`trigger`, `delegatedFromRunId`, `sourceMessageId`, `botOutcomeReturnedAt`, `modelProvider`, `modelId`, `modelPinned`), `tasks`, `threads` (`helperBotId`, `memberUserId`), `messages`, `events`, `artifacts` (read), pages table (read), `space_members`, `bots`, `chat_groups`.

## Behaviour

`H` = `packages/adapters/src/tasks/background-helpers.ts`, `HP` = `background-helpers.prompt.ts` beside it, `RM` = `packages/adapters/src/runs/tools/run-tools-messaging.ts`, `J` = `packages/adapters/src/runs/wakeups/job-reconciler.ts`. Description and schema: `packages/adapters/src/tools/builtin-fleet.tool-definition.ts:112-139`. All prompts and texts of HP word for word.

### Start

| Id | Rule | TS |
|---|---|---|
| T23-1 | Offered in conversational runs, never in the turn that carries a helper's result and never to a helper. Called anyway: `SUBAGENT_DELEGATION_UNAVAILABLE`. | H:61-64, 119-123; HP:36-37 |
| T23-2 | Name: trimmed, 80 characters, `helper` when empty. Task and instructions: trimmed, secrets taken out. | RM:291-307 |
| T23-3 | Provider without model or the reverse: `model_provider and model_id must both be set`. A chosen pair is resolved by the model package; a provider text that is not a catalogue id is not used as a filter. A provider the person declined in this space: `HELPER_MODEL_DECLINED`. Not chosen: the calling run's own model when it is pinned, without a new check. | H:66-104, 124-135 |
| T23-4 | One transaction. Locks: group (`FOR NO KEY UPDATE`), thread, bot (both `FOR UPDATE`). Nonce `background-helper:<effect key>` exists: same answer, nothing new. The bot has 4 active helpers anywhere: `backgroundHelperLimitNote(4)`. | H:136-164 |
| T23-5 | Then, with the lease checked: card message with the block `subagent` (`agentId` = execution id, `running`), without marking the chat unread and **without** the run's id; a thread with `helperBotId`, and `memberUserId` when the chat is private; task with HP's brief; run `queued` with the helper trigger, `sourceMessageId` = card, `delegatedFromRunId`, model pin. | H:165-219 |
| T23-6 | Files and pictures of the message that started the calling run are copied as user messages into the helper's thread, one for each source message, with events. | H:220-250 |
| T23-7 | After the commit: notify, wake the helper. Answer `{ok, name, note}` with `startedNote`. | H:137, 257-262 |
| T23-8 | A helper's turn has a context budget of 128,000 tokens and is asked to finish after 60 tool calls (TOOL-3 takes both numbers). | H:48-52 |

### Return

| Id | Rule | TS |
|---|---|---|
| T23-10 | `return_outcome(run, Completed(text) | Failed(text) | Stopped)`. Lock the card's thread first. Claim: set `botOutcomeReturnedAt` where the run has the helper trigger, has ended, and the mark is empty. Not claimed, or the card is gone: done. | H:264-322 |
| T23-11 | Not completed: every open approval question of the helper in this chat is answered with `deny`, with an event that is allowed for a cancelled run. | H:323-349 |
| T23-12 | Card: `completed` or `failed`, no progress, result text cut to 12,000 characters (`done.` when empty; `stopped` for a stopped one). Event `thread.message.updated`. | H:350-370 |
| T23-13 | No new turn when: stopped; the group is archived or the bot is no longer in it; the person left the space; the bot is archived or in another space. | H:371-388 |
| T23-14 | Otherwise task with `resultPrompt` and run with the helper-result trigger, `delegatedFromRunId` = helper, nonce `helper-result:<run id>`; after the commit notify and wake. | H:389-412, 450-453 |
| T23-15 | What the helper showed in its own thread is attached to the new turn as one message: files, pictures, widgets, products, charts, and of every page only the card with the highest version. A widget only when it is this bot's, of the same group or of none, and of the same private chat; a page only inside the scope of this chat. Never its text or its steps. | H:413-447, 455-524 |
| T23-16 | The pass: helper runs that ended, mark empty, oldest first. Completed: text of the run. Failed, or cancelled as stuck work: failed with the run's error, `unknown error` when empty. Cancelled otherwise: stopped. An error sets `updatedAt` to now. | J:336-384 |

## Access

The helper acts as the same person and the same bot. A helper of a private chat stays private through its thread.

## Transactions and order

Group → thread → bot → run. The whole return is one transaction.

## Build steps

1. Texts in core. 2. Start. 3. Return. 4. Hooks and pass. 5. Limits handed to TOOL-3.

## Acceptance tests

Port the cases of `packages/adapters/src/tasks/background-helpers.postgres.test.ts` and `background-helpers.test.ts`. Also: 1. Five starts at once: four run, one text. 2. The same call replayed. 3. Chat cleared while the helper works: no turn, no error. 4. Person leaves the space meanwhile. 5. Two returns at once: one turn. 6. A widget of another chat is not attached. 7. A private helper is not visible to another member, in no list. 8. Failure with an open approval card: card denied.

## Traps

- The card must not carry the calling run's id, or the end of that run settles it.
- Nothing that lists chats may list threads with `helperBotId`.

## Open points

None.
