# TOOL-22 · A bot's answer goes back to the bot that asked

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-27 (the one function that sends a message from bot to bot, with `return_from` and `delivery_key`), TOOL-8, TOOL-9, TOOL-11, TOOL-14 |
| Grade | B |
| Size | 1 sweep, 4 functions · about 800 new lines without tests |
| Files you may create or edit | new: `crates/db/src/bot_outcomes.rs`, `bins/worker/src/bot_outcomes.rs`, `bins/worker/src/sweeps/bot_outcomes.rs`, `bins/worker/tests/pg_bot_outcomes.rs`; edit: the named hooks in `bins/worker/src/run_end.rs` (or the file TOOL-8 made for "after commit") and TOOL-9's `final_reply.rs` |
| Shared lines | `bins/worker/src/sweeps/mod.rs`: one line between `// areas:start` and `// areas:end` |

## Scope

Runs with trigger `bot_message`: return of the result, of a failure, of "waiting for the user"; the quiet return that keeps the reply out of the chat; the pass that repeats a return that was lost. The tool `message_bot` and the delivery itself are MSG-27.

## Today in Rust

Nothing returns an answer. `runs."botOutcomeReturnedAt"` exists and is never written.

## Tables

`runs` (`botOutcomeReturnedAt`, `sourceMessageId`, `trigger`, `error`, `updatedAt`), `messages`, `steering_messages`, `bots`.

## Behaviour

`M` = `packages/adapters/src/messaging/bot-messages.ts`, `J` = `packages/adapters/src/runs/wakeups/job-reconciler.ts`, `C` = `packages/adapters/src/runs/lifecycle/run-complete.ts`, `X` = `run-fail.ts` beside it, `T` = `packages/adapters/src/runs/turn/run-turn-tools.ts`.

| Id | Rule | TS |
|---|---|---|
| T22-1 | `requester(run)`: the bot that wrote the source message, only when its intent is `request` or `question` (missing = `request`), and only while that bot is in this space and not archived. | M:552-568 |
| T22-2 | `return_outcome(run, text, intent, unread, failed)`. No requester: set `botOutcomeReturnedAt`, done. | M:692-709 |
| T22-3 | Already returned = a message of this run in its chat has a block `bot_message_sent` to the requester with intent `result`. Messages with `status` do not count. Returned and not failed: only set the mark. Returned and failed: one more message with intent `status`, the text of `botMessageFailureAfterResult`, key `auto-outcome-after-result:<run id>`. | M:710-743 |
| T22-4 | Otherwise send with key `auto-outcome:<run id>`; the same key for result and status, so that the end of the run and the pass never both deliver. The text is cut to the limit of a bot message. | M:744-759 |
| T22-5 | The mark is set only after a delivery that succeeded or is not needed, and only on a run that has ended. | M:757, 807-816 |
| T22-6 | **Completed:** the final text with `result`; only progress was posted: that text with `status`. **Failed:** `Could not complete the delegated request: <message>`, `status`, unread. **Stopped because of a loop:** the stop text, `result`, unread. Called after the commit and after the follow-up run is woken. An error is logged and left for the pass. | C:215-229; X:229-238; T:236-250 |
| T22-7 | **Waiting:** a run that pauses for a question, an approval or a secret sends one `status` with the text of `botMessageWaitingText`, key `waiting:<attempt id>`, unread, up to three tries. | M:761-805 |
| T22-8 | **Quiet return**, before the run ends: when the source is a request that can be answered quietly and the run did not turn to the user, deliver with `auto-outcome:<run id>` while the run is still running; `sent` → the reply stays out of the chat. `skipped` and `undelivered` → the reply is shown as usual. Too long for one message: undelivered. | M:630-689 |
| T22-9 | "Turned to the user": a steering message was taken in; or the run posted a user message or a bot message that contains anything but tool activity, except the quiet reply itself. A message whose blocks cannot all be read counts as turned. | M:570-628 |
| T22-10 | `peer_update_ends_quietly`: woken by a status, an FYI or a result that does not answer an own request, and not turned to the user → no visible reply. TOOL-9 asks this function. | M:648-659 |
| T22-11 | **The pass:** runs with trigger `bot_message`, mark empty, status `completed` or `failed`, or `cancelled` with one of the texts of stuck work (TOOL-14); oldest `updatedAt` first, then id; one batch of TOOL-14's size. Text and intent as T22-6; a cancelled one sends its `error` as `status`, unread. A delivery that fails sets `updatedAt` to now, so that it does not block the head of the list. | J:264-335 |

## Access

The message goes out as the run's person in the run's space. MSG-27 checks the target again inside its transaction.

## Transactions and order

Deliver in MSG-27's transaction; set the mark in a second one. A crash between them is repaired by the key.

## Build steps

1. `bot_outcomes.rs` in `crates/db`: requester, returned, turned, mark. 2. The returns. 3. Hooks in end, failure, pause. 4. Quiet return with TOOL-9. 5. The pass.

## Acceptance tests

1. Request → result arrives once; the requester's run starts. 2. The bot already answered with the tool: no second answer. 3. It answered, then failed: one notice. 4. Worker killed after the end and before the return: the pass delivers once; also with two workers. 5. Requester archived: mark set, nothing sent. 6. Wait for an approval: one notice for each attempt. 7. Quiet: reply absent from the chat, present at the requester; with a steering message in between: shown. 8. Too long: shown. 9. Ten undeliverable ones do not stop the eleventh. 10. A result to a `status` message is not returned (no loop).

## Traps

- MSG-27 stops chains of replies by counting hops. Do not count here as well.
- A run that the person stopped is `cancelled` with another text: it returns nothing.

## Open points

- ORG-14 and ORG-23 name TOOL-22 as the writer of a bot-to-bot message. The writer is MSG-27.
