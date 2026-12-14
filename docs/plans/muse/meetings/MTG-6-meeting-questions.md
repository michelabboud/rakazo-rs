# MTG-6 · Asking about a meeting, and meetings in the bot's chat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-3; TOOL-1 (tool registry); MOD-1 (the types of `AskModel`); MOD-13 (the real `AskModel`; until it is built, tests use a fake and the server has no answerer, A2) |
| Grade | **B** (paid model calls, private content) |
| Size | 1 procedure, 1 bot tool, 1 prompt part; about 700 new lines |
| Files you may create or edit | create `crates/db/src/meeting_chat.rs`, `crates/core/src/meeting_chat_prompt.rs`, `bins/worker/src/run_tools/meetings.rs`, `bins/api/tests/pg_meeting_ask.rs`, `bins/worker/tests/pg_meeting_tool.rs`; edit `bins/api/src/rpc_meetings_pg.rs` (the procedure) and `bins/api/src/meeting_answers.rs` (only differences from TS found in step 1) |
| Shared lines | `lib.rs` of db and core: one module line each · `pg_procedures.rs`: `meetings/ask` · `bins/worker/src/run_tools/mod.rs` between `// areas:start` and `// areas:end`: `meetings::register` (TOOL-1) |
| Mount | `meetings/ask` is in `bins/api/src/rpc_registry_fill.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**A** = `apps/api/src/meetings/meeting-answers.ts`, **M** = `packages/adapters/src/meetings/meeting-chat.ts`, **Q** = `packages/adapters/src/meetings/meeting-chat.prompt.ts`, **D** = `packages/adapters/src/meetings/meeting-chat.tool-definition.ts`.

## Scope

`meetings/ask`; bot tool `read_meeting_transcript`; the block `<recent_bot_meetings>` in the instructions of a run.

Not in it: the general tool gate and the loop (runs area); choosing a model, calling it and storing its usage (MOD-13).

## Today in Rust

- `bins/api/src/meeting_answers.rs`: `MeetingAnswers` with the constants (25-36), `transcript_chunks` (121), `limit_evidence` (146). It is used by `rpc_registry_fill.rs` with sample sessions. Keep it and give it the stored turns.
- The worker offers no tool today. TOOL-1 brings `ToolSpec`, `Offer` and `RunToolContext` (`state.tainted`, `source`); use only these.

## Tables

`meeting_sessions`: MTG-3. Read by the tool for **shared** transcripts of the bot, whoever sent the bot.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| A1 | `ask`: `id` 1-128, `question` trimmed 1-4,000. Same session and transcript rules and errors as `meetings/transcript` (own session only). | `packages/contracts/src/meetings/meetings.ts:97-103`; `apps/api/src/meetings/meeting-routes.ts:36-49` |
| A2 | No answerer configured: 503 "Meeting answers are unavailable.". | `meeting-routes.ts:38-39` |
| A3 | Offline deployments (`AskModel::scripted()`, asked before anything else) answer the fixed sentence of TS. | A:44 |
| A4 | With billing on, the person needs access to the model: 403 "An active plan is required to use this bot’s model.". | A:46-48 |
| A5 | The bot's model is resolved for person, space and bot. None, or only the scripted one: 400 with the shared text for a missing model. In Rust: `bot_model`; `AskError::NoModel` is this 400. | A:157-170 |
| A6 | Context window: `BotModel.context_window`, else 16,384. The model's limit is `BotModel.max_output`. Output: the smallest of the model's limit, 1,024 and a quarter of the window. Input: at most 40,000 and 85 % of the window minus output minus 192. | A:16-21, 50-64 |
| A7 | Fewer than 512 tokens left for the transcript, or more than 12 parts: 400 "Connect a model with a larger context window to ask about this transcript.". | A:65-75, 191-209 |
| A8 | One part: one call. More: one evidence call per part at the same time (at most 720 characters each), then one answer call over the non-empty notes. | A:80-105 |
| A9 | A long turn is split between characters, each piece with speaker and time. | A:211-232 |
| A10 | All calls share 45 s and the request's cancellation; a failure or the end of the request stops the others. | A:77-78, 106-108 |
| A11 | The model's text is read as JSON, also inside a code fence; answer 1-8,000 characters. Anything else, also `AskError::Refused` and `Temporary` of `ask`: 503 "The bot couldn’t answer this question. Try again.". The error's own text is not shown. | A:22-23, 140-152, 179-189 |
| A12 | Every call has its own operation id `meeting-answer:<id>` and kind `Answer`. `ask` stores the usage for person, space and bot itself; do not store it a second time. | A:117-124 |
| A13 | A "meeting chat" run: the thread is this bot's one-to-one chat, not a group and not an external conversation, and the run was started by a person, or is a follow-up to a person's message of this thread that did not come from a channel. | M:30-45 |
| A14 | Meetings shown to a run: this space and bot, `shareTranscript`, closed, processing or ready; newest by `closedAt`, then `id`; 5. If none of the five is ready, the newest ready one is added. | M:47-78 |
| A15 | The block: the exact lines of Q:20-37; the line about the tool only when the tool is offered; JSON list with `id, platform, endedAt, transcript, artifact`. No meeting: no block. | Q:14-39 |
| A16 | The tool is offered only when A14 has a ready meeting. Name, description and input schema as in TS; read only. | D:3-20; `packages/adapters/src/runs/assembly/run-assembly.ts:41-62`; `packages/adapters/src/runs/tools/run-tool-selection.ts:371` |
| A17 | Wrong arguments, not a meeting chat, or the turn received a message from outside: `{"error":"A meeting in this bot’s chat is required."}`. | `packages/adapters/src/runs/tools/run-tools.ts:93-97` |
| A18 | Without `meeting_id`: 10 ready meetings before the cursor, with `next_before` when there are more. | M:80-112 |
| A19 | With it: 8,000 characters from `offset`, `next_offset` or null; attendees only at offset 0 (50 people, 10 stays each, `attendees_complete`). Unknown: `{"error":"The meeting transcript is unavailable."}`. | M:114-134; `meeting-transcript.ts:64-85`; `run-tools.ts:101-102` |
| A20 | In the saved turn the tool's result is replaced by the sentence of TS, so the transcript is not stored a second time. | Q:3-4; `packages/adapters/src/runs/turn/turn-checkpoint.ts:70` |

## Access

`ask` is for the person who sent the bot. The tool reads what was shared with the bot, also when another member sent it; that is why A13 and A17 limit where it may be used. The condition on space and bot is in every query.

## Transactions and order

Reads only. The transcript is opened first; then the connection is returned to the pool; then the model is called.

## Build steps

1. Compare `meeting_answers.rs` with A line by line; fix differences; list them.
2. `meeting_chat.rs`: `recent(space, bot)`, `list_ready(space, bot, before)`, `read(space, bot, id, offset)`.
3. `meeting_chat_prompt.rs`: the block and the two constants.
4. Handler with an `Option<Arc<dyn AskModel>>` (MOD-1); `None` is A2. No own trait for the model.
5. Tool registration with the run context (space, bot, person, thread, trigger, "outside message" flag). If the run context does not carry one of these yet, stop at this step and report which.

## Acceptance tests

1. Ask with a scripted runtime: A3; with a fake model: one call for a short transcript; its prompt contains the encoded question once. (A8)
2. A long transcript: several evidence calls, one answer call; the fake saw a different operation id and kind `Answer` in each. (A8, A12)
3. More than 12 parts; a small window; a question that leaves too little room. (A7)
4. A turn of 32,000 characters with characters outside the basic plane is split without loss. (A9)
5. The model answers with a fence, with prose, with nothing, with `Refused`, with `Temporary`, after 45 s. (A10, A11)
6. No model, no plan, no answerer. (A2, A4, A5)
7. Another member, former member, other space, signed out, not ready: the same answers as `meetings/transcript`. (A1)
8. Recent block: five processing meetings and an older ready one; an unshared meeting is absent; a meeting of another bot is absent. (A14, A15)
9. Tool: paging over 25 meetings, two with the same `closedAt`; paging over a transcript; attendees only on the first page. (A18, A19)
10. Tool in a group thread, in a channel run, and after a message from outside: A17.

## Traps

- `offset` counts UTF-16 units in TS. Use the same unit, so a running chat can continue across servers.
- `closedAt` in the cursor has milliseconds; compare with the same precision.
- The transcript must not appear in logs or in error texts of a failed model call.

## Open points

- `ask` is deprecated in TS but still used by older phones. It stays.
- Step 4 needs the types of MOD-1, step 5 those of TOOL-1. If one is not there, deliver the other steps with tests and report that step as open; do not invent the interface.
