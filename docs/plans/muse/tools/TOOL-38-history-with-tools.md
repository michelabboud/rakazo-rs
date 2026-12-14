# TOOL-38 · What a run sees of its own earlier work

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-2 (`agent.*` events), TOOL-3 (tool messages in the loop), TOOL-10 (saved turn), PAG-19 (reading stored files), PAG-5 (`model_picture`) |
| Grade | B |
| Size | about 950 new lines |
| Files you may create or edit | new: `bins/worker/src/run_context/{tool_history,pictures,resume}.rs`, `crates/db/src/run_tool_history.rs`; edit: `bins/worker/src/run_context/{mod,pg,history}.rs`, `bins/worker/src/run_context/history.sql` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_tool_history;` |

## Scope

Earlier tool calls and results in the history, pictures of the current and the last messages, the note about pictures that cannot be shown, and the history of a run that resumes after an answer.

Not here: summaries and recall (MEM-9, MEM-10), the window and the labels of speakers (exist), writing the events (TOOL-2, TOOL-9).

## Today in Rust

`history.rs` `assemble_history` builds labelled text rows with the reach `All`, `Recent`, `None`. `pg.rs` `history_rows` reads the window. `crates/adapters/src/context.rs` has the pruning and shortening of old tool results (`select_context` and what it calls) with token counts; nothing calls it with tool rows. Use it; do not write a second one.

## Tables

`messages` (`blocks`, `runId`, `botId`, `seq`), `thread_events` (tool events and transcript segments of a run), `runs` (`userId`, `status`), `artifacts` (metadata of pictures).

## Behaviour

`H` = `packages/adapters/src/runs/assembly/run-assembly-history.ts`, `D` = `packages/db/src/threads/messages.ts`, `C` = `checkpoint-answer-history.ts` beside H, `X` = `run-assembly-context.ts`, `P` = `packages/adapters/src/runtime/context/history-replay.prompt.ts`, `S` = `history-speakers.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T38-1 | Tool calls of an earlier run are shown only to the **same bot** and only when the earlier run had the **same user**. Others see the messages alone. | D:245-268 |
| T38-2 | A reply has two stored forms. The **transcript** (exactly what this bot's model was sent) is used for the bot's own replies, unless the reply is partial. The **segments** (text and steps) are used when there is no transcript. Without both, one text row. Neither form is used for people, for another speaker, or when T38-1 says no. A partial reply gets the note `PARTIAL_REPLY_NOTE` as a last piece. | H:82-137 |
| T38-3 | What a call shows (input, result, note) comes from the stored segments as they are; nothing is cut here. Two cuts exist already in `history.rs` and only for a routine outside its chat: 2,000 characters a message, 16,000 in total. Such a message is replayed as text, without calls. | H:39-46, 132, 151-167; `bins/worker/src/run_context/history.rs:16-20` |
| T38-4 | A replayed result from outside is wrapped by the text of P. The run counts as tainted when one is in its history (`history_replays_outside_content`, read by TOOL-39). | P:1-38; `run-assembly-capabilities.ts:919-926` |
| T38-5 | The own run's messages (a card, an interim message) are not history. Messages that wait for this run are marked as today. | D:104-203 |
| T38-6 | A routine outside the chat reads its earlier results and the last messages with the conditions of the cited SQL; the numbers are the constants `ROUTINE_EARLIER_RESULTS` and `ROUTINE_RECENT_MESSAGES`, already in `history.rs`. | D:76-96, 205-243 |
| T38-7 | In a chat with several speakers, results, notes and reply texts are neutralised; call arguments are not. | H:84-121; S |
| T38-8 | Pictures of the current message: read through the file store, reduced by `model_picture`, given with the prompt. A picture that cannot be read or is of a kind the model does not take is named in the note of the cited function. | D:270-299; X:356-359; `packages/adapters/src/runs/turn/run-turn-images.prompt.ts` |
| T38-9 | A model that sees no pictures keeps the marker `[image: …]` and gets no picture part, also in the history. | X:544-555 |
| T38-10 | Pictures of earlier messages: newest first, without the current message, up to the model's limit minus the pictures of this turn. Without a limit: the limit of the cited function. Then the newest screenshot of a step is added when there is room. | X:540-554; `packages/adapters/src/runs/turn/run-turn-images.ts:366-426` |
| T38-11 | Order of the request: summary · history · recalled memory. Recall after the history, so that the history stays a prefix the provider can cache. | X:504-529, 556 |
| T38-12 | Resume after an answer: the cards this run has asked and that are answered leave the history, because the saved turn holds them. The answering message loses its answer text, not its files. A quote of the whole card loses the answer; a selected excerpt stays. | C:10-109 |
| T38-13 | Answer text counts as the answer when it equals it after trimming, or when both choose the same option. | C:57-66 |
| T38-14 | Returned next to the history: ids of messages that are represented, and the reply context of each answer for TOOL-10. | C:50-51, 93-109 |
| T38-15 | A failed read of pictures or of old tool events lets the run go on without them; a warning names the class and the run. The messages themselves are needed: their failure sends the run back to the queue. | H:287-311 |

## Access

The thread's read rules are those of `history.sql`. T38-1 is a condition in the SQL that reads tool events, with the run's user and bot as parameters, not a filter afterwards.

## Build steps

1. `run_tool_history.rs`: events by `run_id = ANY($1)`, joined to `runs` with the conditions of T38-1, ordered by run and `seq`; at most the runs of the message window. 2. `tool_history.rs`: pure grouping and cutting. 3. `pictures.rs`. 4. `resume.rs`. 5. Insert in `mod.rs`; token budget with `context.rs`.

## Acceptance tests — in `bins/worker/tests/pg_run_context.rs` if it exists, else new `bins/worker/tests/pg_tool_history.rs`

1. Two turns with two calls each: exact order of rows. 2. Another member's run in the same chat: messages visible, calls not. 3. Another bot of the group: calls not visible. 4. A partial reply: segments plus the note, no transcript. 5. A web result in the history taints the new run. 6. Three pictures with a limit of two; a text-only model; a deleted file: note, run completes. 7. Resume after a card answered by button, by text, by text with a file, by a reaction. 8. An answer below an older card that is outside the window. 9. A run of a routine outside the chat: earlier results, no calls of chat runs. 10. 500 messages with calls: the request stays below the model's budget, the newest turn is whole.

## Traps

- Event payloads are sealed. Open them with the thread's key; one unreadable event removes its turn's calls, not the message.
- A call without a result (the run was stopped) gets the result text the loop uses for an interrupted call (TOOL-10). Providers refuse a call without an answer.

## Open points

- None.
