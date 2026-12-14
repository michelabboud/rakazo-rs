# TOOL-9 · What the chat shows while a bot works, and the final reply

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-2, TOOL-3, TOOL-8, TOOL-10 |
| Grade | B |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | new: `bins/worker/src/run_turn/{events,progress,steps,silence,final_reply,loop_guard,lease_watch}.rs`, `bins/worker/src/run_tools/message_user.rs`, `crates/core/src/runs/reply_text.rs`; edit: `bins/worker/src/dispatch.rs` (its event loop moves to `events.rs`) |
| Shared lines | `bins/worker/src/run_turn/mod.rs`: the new modules · `bins/worker/src/run_tools/mod.rs`: `pub mod message_user;` and its line between `// areas:start` and `// areas:end` · `crates/core/src/runs/mod.rs`: `pub mod reply_text;` |

## Scope

Handling of the runtime's events for one run: live text, the working line, tool steps and what later turns may read of them, interim messages, the tool `message_user`, silence, stopping a loop, the final reply; noticing that the run was stopped.

Not here: the database end of the run (TOOL-8), pausing (TOOL-11, TOOL-5), helpers' cards (TOOL-23).

## Today in Rust

- `dispatch.rs::handle_run_continue` writes live output only into `rakazo_runs.events`; the chat's stream reads the table `events`, so people see nothing until the end. Public API tasks read `rakazo_runs.events` (`crates/db/src/public_tasks.rs::project_events`): keep writing there.
- Reuse: `tools_executor.rs` (`advance_tool_call_loop_guard`, `advance_over_limit_action_calls`, `loop_guard_stop_text`, `over_limit_stop_text`, `tool_result_fingerprint`, `humanize_tool_name`); `run_context/reply.rs`.

## Tables

`events` (`thread.progress`, `thread.meta`, `agent.tool.called`, `agent.tool.completed`), `messages`, `runs`.

## Behaviour

TS root `packages/adapters/src/runs/`.

| Id | Rule | TS |
|---|---|---|
| T9-1 | State of one reply: port the fields of `ReplyState` and its saved form. Times in ms. An unreadable saved form is logged and starts empty. | `lifecycle/run-progress.ts:49-95`; `assembly/reply-snapshot.ts:6-111` |
| T9-2 | Thinking: event `thread.meta {activity:{thinking}}` with the lease, only on change; off at the first text, tool, progress, question, turn end and at the end of the run. Not in background runs. A refused write is ignored. | `turn/run-turn.ts:58-77, 93-106, 169-174` |
| T9-3 | Text is added to the reply and, at most every 250 ms, sent as `thread.progress {delta or text, streaming: true, shown?: true}`. The first is `text`, later ones `delta`. `shown` only in chat mode. | `turn/run-turn.ts:319-350`; `lifecycle/run-progress.ts:265-300` |
| T9-4 | Secrets are redacted across chunk borders: a tail that could begin a secret is held back. | `core/src/messages/events.ts:840-893`, `run-progress.ts:80` |
| T9-5 | Nothing live for triggers `routine`, `webhook`, background, and for `follow_up` that may end silent. Text that may still become `NO_RESPONSE` is held. | `run-progress.ts:230-263`; `turn/run-turn.ts:260-317` |
| T9-6 | Two model answers in one reply are joined with a blank line unless one side has white space. | `lifecycle/user-progress.ts:76-85` |
| T9-7 | Tool called: first send held text; add the step (`pendingToolNames`, `toolCalls`); turn text before it into narration (T9-9); then event `agent.tool.called {name, executionId}`. A call that is already in the saved reply is not added again. | `turn/run-turn-tools.ts:47-102` |
| T9-8 | Tool ended: event `agent.tool.completed` with the fields at the cited lines; a command with a non-zero code is `error`; no error text for tools that handle secrets; a paused call has outcome `paused`. Writing it never fails the run. | `turn/tool-completion-audit.ts:37-167` |
| T9-9 | Narration: when the budget allows and it has at most 500 characters, it becomes a chat message; else a note on the last step and the working line (60 characters). Budget: 3 per run and only after 60 s; a first message at once in a browser or desktop task; not for `routine`, `webhook`, `bot_message` and background. | `lifecycle/run-progress.ts:103-145, 302-396`; `lifecycle/user-progress.ts:8-61`; `assembly/run-replies.prompt.ts:45-52` |
| T9-10 | An interim message has nonce `user-progress:{run}:{index}:{time36}:{random}`. In a 1:1 connected chat it is also handed to the delivery queue of the messaging area at once. | `run-progress.ts:151-184`; `user-progress.ts:87-98` |
| T9-11 | Own message arrived meanwhile (`steered`): the budget starts again at most 3 times, at least 60 s apart; the next answer may be posted at once. | `turn/run-turn.ts:392-440` |
| T9-12 | `message_user`: description and schema verbatim from `packages/adapters/src/tools/builtin-conversation.tool-definition.ts:168-187`. Order: redact → cut to the limit (`RAKAZO_MESSAGE_USER_MAX_CHARS` or 500, with `…`) → empty text `{"error":"message is required"}` → flush live progress → publish pending narration. A cut text answers `{ok:true, truncated:true, note}` with the note verbatim, otherwise `{ok:true}`. The same text as the last interim text is not posted again, unless it answers a message the person just sent. In reply mode `chat`, when neither durable progress, nor the long-task notice, nor the unwatched update is allowed, the text becomes the working line and the candidate for the final reply; the result stays `{ok:true}`. Otherwise it is posted as an interim message; in mode `messages` the working notes are then emptied. No effect row. | `runs/tools/run-tools-messaging.ts:308-354`; `lifecycle/user-progress.ts:42-74` |
| T9-13 | Steps: equal neighbours are counted together; each step may have `note` and `outcomes {succeeded, failed, stopped}`. | `packages/core/src/messages/events.ts:440-484, 532-554` |
| T9-14 | For later turns the arguments (1,000 characters) and result (8,000) of at most 40 calls are kept, redacted, in `toolHistory` only. Limits and shapes as cited. | `turn/tool-step-calls.ts:1-276`; `events.ts:486-510` |
| T9-15 | The last screenshot of a step is saved as a file of the chat and shown on that step. Until the artifact function exists in `rakazo_db`, leave it out and report it. | `turn/tool-step-calls.ts` (`saveLatestStepScreenshot`) |
| T9-16 | Loop guard: before a call is accepted, advance it with the previous call's result fingerprint and the response number. When stuck: abort the runtime, post the steps with outcome `stopped`, finish as completed with the stop text (no text in background runs), log reason and count. | `turn/run-turn-tools.ts:103-137, 172-250`; `turn/tool-loop.ts:54-199` |
| T9-17 | Silence: `NO_RESPONSE` alone (also repeated) means no message. Allowed for triggers `reaction`, `routine`, `webhook`, background, and for a group member nobody named, who did no work. A stray token at the edge of a real reply is removed. | `assembly/silent-reply.ts:1-175`; `assembly/run-replies.prompt.ts:29-37`; `lifecycle/run-complete.ts:377-409` |
| T9-18 | Final reply, in this order: held notes when nothing follows the last step; held preview; repeated last message dropped in messages mode; steps flushed with outcomes; silence; fallback text (`done.` or the given one); after interim messages a reply of only steps is dropped; redact; a known secret left in it fails the run with `"refusing to persist a secret in the thread"`. | `lifecycle/run-complete.ts:325-449`; `assembly/run-replies.prompt.ts:123-146`; `user-progress.ts:117-128` |
| T9-19 | A request of another bot that gets only the token answers `"Nothing new to add."`. Tool steps with only the fallback notice fail the run with `TOOL_STEPS_WITHOUT_RESPONSE`. | `silent-reply.ts:130-150`; `run-complete.ts:399-447` |
| T9-20 | Unread: as `completionMarksUnread`. | `lifecycle/run-notifications.ts:403-413` |
| T9-21 | Stop is seen at once: while the turn runs, listen on the topic T5's cancellation uses and check the run once after subscribing, and every second when there is no listener. Lost = row gone, `cancelled`, other owner or other fence → abort, write nothing more. | `turn/run-turn.ts:177-258` |
| T9-22 | Replies of type `messages`: text while working is private; the final text is the last message. | `assembly/run-replies.prompt.ts:57-82`; `run-complete.ts:333-373` |

## Access

Only events and messages of the claimed run; all writes carry the lease (TOOL-2).

## Transactions and order

Events of one run are handled one after the other. An event is written before the next runtime event is read; a tool's own messages may come between, with their own numbers.

## Build steps

1. `reply_text.rs`: pure text functions (T9-5, 6, 9, 13, 17, 18 parts). Port `lifecycle/user-progress.test.ts`, the cases of `silent-reply` and `turn/tool-step-outcomes.test.ts`.
2. `steps.rs`, `progress.rs`, `silence.rs`, `final_reply.rs`.
3. `events.rs`: the loop with all event kinds; unknown kinds are an error.
4. `lease_watch.rs`, `loop_guard.rs`, `message_user.rs`.

## Acceptance tests — `bins/worker/tests/pg_run_progress.rs`

1. Text in 5 chunks within 1 s: first `text`, then `delta`; after the end no `thread.progress` row (T9-3, TOOL-8).
2. A secret split over two chunks never appears in an event (T9-4).
3. Routine run: no live row; `NO_RESPONSE`: no message, run completed (T9-5, 17).
4. Tool with text before it at 10 s: a note on the step; at 70 s: a message (T9-9).
5. Four long notes: three messages (T9-9). After an own message the budget starts again (T9-11).
6. `message_user` with 600 characters: cut, the result says so (T9-12).
7. Six equal failing calls: stopped, steps `stopped`, text with count (T9-16); 24 changing answers: not stopped.
8. Stop by a person in a long tool: aborted within 2 s, no completed message (T9-21).
9. Final reply cases from `run-complete.ts:326-449`: one per branch.
10. Kept calls: only in `toolHistory`, 41st call not kept (T9-14).
11. Public API task: its event list is the same as before.

## Traps

- The worker handled one database write per token before; keep the 250 ms limit also for `rakazo_runs.events`, whose whole array is rewritten each time.
- Do not write live text into a log.

## Open points

- None.
