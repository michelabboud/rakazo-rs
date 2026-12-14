# TOOL-10 · Saving a turn, resuming it, and taking in new messages meanwhile

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-2, TOOL-3, T5 |
| Grade | B (a wrong resume repeats an action or loses an answer). Deep review after the run. |
| Size | about 1,100 new lines without tests |
| Files you may create or edit | new: `crates/db/src/run_turns.rs`, `crates/db/src/steering.rs`, `crates/adapters/src/pi_loop/{checkpoint,resume,steer}.rs`, `bins/worker/src/run_turn/{mod,saved,steering}.rs`; edit: `crates/adapters/src/pi_loop/mod.rs`, `bins/worker/src/dispatch.rs`, `bins/worker/src/run_context/mod.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_turns;`, `pub mod steering;` · `bins/worker/src/lib.rs`: `pub mod run_turn;` |

## Scope

The saved turn (messages with the model, open calls, counters), its save under the run's lease, its restore after a pause, restart or hand-over, and messages of the person that join the running turn.

Not here: questions and approvals themselves (TOOL-11, TOOL-5), the new run for messages nobody took (TOOL-8), stopping the worker (TOOL-13), computer-mode models (TOOL-18 sets the field; this package keeps it unchanged).

## Today in Rust

- `rakazo_runs.checkpoint` holds a small Rust-only JSON for approval pauses; `PreparedRun.saved_thread`, `AgentRunRequest.{turn_checkpoint, on_checkpoint, resume_tool_result, claim_steering, yield_signal}` exist; `pi_runtime.rs` reads none of them.
- `run_context/mod.rs` already words steering as "The person sent this while you were working…" for messages found when a run starts.
- `crates/auth/src/content_crypto.rs` has `ContentLocation`, seal and open for one text.

## Tables

- `external_effects`, one reserved row per run: `kind = status = 'runtime_checkpoint'`, `"idempotencyKey" = '["runtime_checkpoint","<run id>"]'` (compact JSON), `request` `{}` or `{introEffects: […]}`, `result` a JSON string: the sealed or plain turn text. Seal location: table `external_effects`, column `result`, row id = that key, owner = run id.
- `steering_messages`: `"messageId"`, `"botId"`, `"userId"`, `"runId"` null, `"originTrigger"` null, `"claimedAt"` null, model pin columns. Unique (`messageId`, `botId`).
- `runs`, `threads."nextMessageSeq"`, `messages`, `messaging_identities` (provider, address, userId).

## Behaviour

Saved turn:

| Id | Rule | TS |
|---|---|---|
| T10-1 | Format: the JSON object `TurnCheckpoint`, version 1, same field names as TS. Unknown fields are kept on rewrite. | `packages/adapters/src/runs/turn/turn-checkpoint.ts:30-56` |
| T10-2 | Saving needs the lease: in one transaction the run row is updated where status `running`, owner and fence match; zero rows → `"Run lease expired before checkpoint"`, nothing saved. Then upsert of the reserved row. | `packages/db/src/runs/run-turn-checkpoint.ts:79-112` |
| T10-3 | Load: no row or null → none. A sealed text whose key belongs to another space is an error, not "none". | `run-turn-checkpoint.ts:47-77` |
| T10-4 | Drop (a pause without a resumable turn): delete the row when `request` is `{}`, else set `result` null. Same lease condition. | `run-turn-checkpoint.ts:114-136` |
| T10-5 | Before saving, results of `read_meeting_transcript` and `read_tool_result` are replaced by their fixed notes; other text results lose an expired kept-result notice. | `turn-checkpoint.ts:58-89` |
| T10-6 | The saved messages are those sent in the last request plus what was added since. `historyMessageIds` = history messages this turn already stands for. `toolCallCount` is the count so far, plus one when the open call is a question or takeover. | `packages/adapters/src/runtime/pi/pi-runtime-checkpoint.ts:123-188` |
| T10-7 | `executionMode` is `sequential` when a call of the last response was sequential or while open calls are being replayed, else `parallel`. | `pi-runtime-checkpoint.ts:139-153` |
| T10-8 | A parallel response: results of finished sibling calls are appended to the saved messages. A call that was never started has no result. | `pi-runtime-checkpoint.ts:113-121, 190-214` |
| T10-9 | Capture is cheap (before each call, in memory). Writing happens only when the turn pauses or is handed over. | `tools/pi-runtime-tools.ts:542`; `packages/adapters/src/runs/turn/run-turn-pause.ts:37-38, 134` |
| T10-10 | `effectOccurrences` from TOOL-1's counters is saved and restored, so a repeated call after resume keeps its key. `reply` holds TOOL-9's snapshot. | `turn-checkpoint.ts:46-51` |

Resume:

| Id | Rule | TS |
|---|---|---|
| T10-11 | Accept only version 1 with the field types of the cited check, else the run fails with `"Unsupported turn checkpoint"`. Trailing assistant messages with stop reason `aborted` or `error` are removed. When provider or model differ, thinking parts are removed. | `turn-checkpoint.ts:91-129` |
| T10-12 | Open calls = calls without a later result, matched in transcript order, because ids may repeat. | `turn-checkpoint.ts:139-149` |
| T10-13 | Parallel: every open call but the pending one gets the uncertain result (T1-14 text) as an error result and does not run. Sequential: all open calls run in order, the pending one first. | `packages/adapters/src/runtime/pi/pi-runtime.ts:1156-1183` |
| T10-14 | The pending call, when it is `ask_user` or `request_takeover` (also inside `use_tool`, with arguments as object or JSON text up to two layers), is not run: its result is `resume_tool_result.content`, or the prompt when there is none. | `pi-runtime-checkpoint.ts:16-68`; `pi-runtime.ts:1191-1206` |
| T10-15 | Any other pending call runs through the normal path with its saved arguments; TOOL-1's row decides (approved → runs once; completed → stored result). A tool that no longer exists: `"Pending checkpoint tool is no longer available"`. | `pi-runtime.ts:1189-1213` |
| T10-16 | If a replayed call pauses or ends the turn, stop there. | `pi-runtime.ts:1242-1252` |
| T10-17 | Chat messages that came in since and are not in `historyMessageIds` are added. When the saved list is empty they go before the saved turn, else after it. Then trailing old replies of the bot are removed. If the last message then is not the answered call's result, the answer text is added as a last user message. | `pi-runtime.ts:1257-1333` |
| T10-18 | The saved system prompt is used, not a new one. | `pi-runtime.ts:413-416` |

New messages in a running turn:

| Id | Rule | TS |
|---|---|---|
| T10-19 | `claim_steering(seen)` is called at the start and after each step that ran tools, not when the turn is ending. | `pi-runtime.ts:353, 819-829` |
| T10-20 | In one transaction, thread locked first: the run must be `running` with this lease, else nothing. Trigger `created` takes nothing. | `packages/db/src/threads/thread-steering.ts:53-77` |
| T10-21 | Which rows: `botId` of the run, `userId` of the run's person, message in this thread, id not seen, and addressed to this run or open and from the same conversation. The same conversation: app run ↔ `originTrigger` null; direct line ↔ `messaging` without a channel block; channel ↔ `messaging` with the same channel id. A run that is not conversational takes only rows addressed to it. | `thread-steering.ts:110-153` |
| T10-22 | A run whose source message lost entries when read takes only rows addressed to it. A result run of a helper uses the conversation of the run it came from, at most two steps back. | `thread-steering.ts:78-121` |
| T10-23 | Claimed rows get `runId` and `claimedAt = now()` where `claimedAt` is null; an event `run.steering.claimed` with `{steeringIds, nextMessageSeq}` (and `externalSafe` for helper results) is written in the same transaction. | `thread-steering.ts:155-185` |
| T10-24 | Origin: `webhook`, `routine`; `user` when the run's person wrote it (in a channel: when the sender's address belongs to that person); `messaging`; else `member`. | `thread-steering.ts:186-232` |
| T10-25 | Text given to the model: `midTaskMessagePrompt(text, can_message_user)` for `user`, `midTaskMessageFromPrompt(text, origin)` otherwise. At the start of a turn instead: the prompt, then `"\n\nAdditional user context:\n"` and the texts, one per line. | `packages/adapters/src/runs/assembly/run-replies.prompt.ts:148-173`; `pi-runtime.ts:405-412, 838-852` |
| T10-26 | In a group the person's text gets the same speaker label as the prompt; a text from others has such labels neutralised. | `pi-runtime.ts:397-404` |
| T10-27 | The event `steered {from_run_user}` is emitted in stream order. TOOL-9 uses it. | `pi-runtime.ts:853-857` |

Hand-over between steps:

| Id | Rule | TS |
|---|---|---|
| T10-28 | When `yield_signal` is set, after a step with tool results and with nothing pausing, ending or still running, the loop emits `yielded {checkpoint, answer}` and waits. `true` → the turn ends silently. `false` → it goes on and does not try again. | `pi-runtime.ts:733-759` |
| T10-29 | The worker saves the turn, then releases the run as `queued` due now, and answers `true`. Any failure answers `false`. | `packages/adapters/src/runs/turn/run-turn.ts:448-463` |

## Access

Steering rows of another person are never read into this run. Checkpoint text never goes into an event, a log or an API answer.

## Transactions and order

Claim: thread → run → steering rows → event. Save: run row → reserved row. Both are short; no model call inside.

## Build steps

1. `run_turns.rs`: `load`, `save`, `drop_turn`, `clear_in(tx, run_ids)`, seal and open. Round-trip test with a row written by the TS format (fixture from `packages/db/src/runs/run-turn-checkpoint.ts` rules).
2. `pi_loop/checkpoint.rs`, `resume.rs`: pure functions first.
3. `steering.rs`: `claim`, with T10-21 as one SQL condition per conversation kind.
4. `steer.rs`, loop hooks, `yielded`.
5. Worker: pass `turn_checkpoint`, `on_checkpoint`, `claim_steering`, `yield_signal`, `resume_tool_result`. A paused run's small JSON in `rakazo_runs.checkpoint` is still read for runs paused before this change.

## Acceptance tests — `bins/worker/tests/pg_saved_turn.rs`, pure cases beside the code

1. Save with a lost lease: error, no row (T10-2). Other space's key: error (T10-3).
2. Parallel response, call 2 of 3 pauses, 1 finished, 3 running and finished: saved with two results (T10-8).
3. Resume after an answer: the model sees the answer as the result of the question, no second question (T10-14).
4. Resume after approval: the tool runs once; a second resume returns the stored result (T10-15).
5. Crash with two parallel effect calls, one unresolved and not pending: uncertain result, not run (T10-13).
6. A message arrives while the card waits: order as in T10-17, both variants of `historyMessageIds`.
7. Counter: occurrence numbers and `toolCallCount` continue (T10-6, 10).
8. Steering: own message joins; another member's does not; a channel message joins only its channel's run; a routine run takes none; trigger `created` takes none (T10-20, 21).
9. Two workers claim at once: each row claimed once (T10-23).
10. Text forms with and without `message_user`, and in a group (T10-25, 26).
11. Hand-over: the next attempt continues with the next model request; the finished tool does not run again (T10-28, 29). Saving fails: the turn goes on.
12. A TS-written checkpoint fixture with one finished and one open call resumes.

## Traps

- `"leaseFence"` must be the canonical one. The update in T10-2 changes nothing but takes the row lock.
- `result` is a JSON **string** column value, not an object.
- Do not log a parse error with the text in it.

## Open points

- `retireIntroTurnCheckpoint` (`run-turn-checkpoint.ts:138-157`) belongs to a new bot's introduction; TOOL-11 uses it.
