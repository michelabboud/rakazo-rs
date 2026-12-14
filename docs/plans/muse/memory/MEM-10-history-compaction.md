# MEM-10 · Summarising a long conversation

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-4 (saving the summary to the memory service), MEM-8 (`space_hold.rs`); BIL-13 for charging (see Open points) |
| Grade | **B**: a model call in a job, writes against a clear |
| Size | one job; about 700 new lines without tests |
| Files you may create or edit | create `crates/db/src/history_compaction.rs`, `bins/worker/src/memory/compact.rs`, `bins/worker/tests/pg_history_compaction.rs`; edit `bins/worker/src/dispatch.rs` (C1 and registration), `bins/worker/src/run_context/history.rs` (make the block-to-text and speaker functions `pub(crate)`) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod history_compaction;` · `bins/worker/src/memory/mod.rs`: `pub mod compact;` |

## Scope

The job `history.compact` and the place that enqueues it. Reading the summary in a run exists.

## Today in Rust

`crates/adapters/src/context.rs` has the pure half, unused: `should_enqueue_compaction` (2417), `next_compaction_batch_range` (2429), `summarize_timeout_ms` (2538), the constants of lines 90-120, `escape_prompt_data`, `utf16_len`, `slice_utf16`. `run_context/pg.rs` opens `threads."historyCompactionSummary"` with its seal location; write with the same one. Model choice of a run: `run_context/model_settings.rs`. `AgentRunRequest.allow_silent_empty`, `usage_operation_kind`.

## Tables

`threads`: `"historyCompactionSummary"` (sealed text), `"historyCompactedUpToSeq"` integer or null (inclusive), `"historyCompactionGeneration"`, `"historyCompactionRetryAfterSeq"` integer or null, `"nextMessageSeq"`, `"memberUserId"`, `"memberBotId"`. `events`, `messages`, `space_members`.

## Behaviour

HC = `/home/michel/projects/rakazo/packages/adapters/src/runtime/context/history-compaction.ts`, HP = `history-compaction.prompt.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| C1 | After a completed run: enqueue when the context strategy is `current` and `nextMessageSeq - (cursor or -1) - 1 >= 100`. Payload `{threadId, userId}` (the run's person), key `history.compact:<thread>`, 4 attempts. A failure is logged only. | `runs/lifecycle/run-complete.ts:451-478`; HC 35-56; `packages/adapter-kit/src/background-jobs.ts:759-766` |
| C2 | The job ends at once when the strategy is not `current`. A paused space holds it. | `runs/wakeups/background-job-handlers.ts:506-509` |
| C3 | Bot = `botId` or `memberBotId`. None (group, channel): end. | HC 222-224 |
| C4 | The requester is not the thread's person and no longer a member: end. | HC 226-237 |
| C5 | `nextMessageSeq < historyCompactionRetryAfterSeq`: end. Stored summary over 20,000 UTF-16 units: permanent failure `existing_summary_too_large`. | HC 241, 252-255 |
| C6 | Batch: the 50 messages after the cursor, ascending. A gap in `seq`: permanent failure `message_coverage_gap`. Empty: end. | HC 305-326 |
| C7 | Old rows: generation 0, cursor set, no summary. Then the batch is everything up to the cursor: newest 201; over 200 → `legacy_coverage_too_large`; not ending at the cursor, a gap, or not starting at 0 without an event `thread.cleared` → `legacy_coverage_gap`; cursor below 0 → `legacy_cursor_invalid`. No message there: C6. The cursor stays where it was. | HC 242-303 |
| C8 | Permanent failure: one error log `history.compact failed permanently` with thread id and reason; the job is done, nothing changes. The last failed attempt logs reason `attempts_exhausted`. | HC 155-201 |
| C9 | Transcript: `<speaker>: <text>` joined by blank lines. Bots by their current name in this space, also archived ones and the sender of a relayed message, else `another bot`; people as `User`, and by name only in a space with two or more members; a channel message is `User`; other roles by role. Names are cleaned as in a run's history. | HC 328-353; `history-speakers.ts:14-38, 135-144` |
| C10 | Over 40,000 units: keep the leading messages that fit and shorten the batch. C7's batch over the limit: permanent failure `legacy_transcript_too_large`. Not even the first fits: only that message, cut on a whole character, then `\n\n[Message truncated to fit compaction budget]`, within the smaller of 40,000 and what C11 leaves. | HC 354-389 |
| C11 | Prompt text with and without an earlier summary, and the instructions, exactly as HP 9-27. The earlier summary is escaped. Prompt over 68,000 units: permanent failure `prompt_exceeds_timeout_budget`. | HP 9-27; HC 142-143, 390-396 |
| C12 | Model: the one a run of this bot for the requester (else the thread's person) would use, with that person's key. Nothing usable (scripted): information log, end, cursor unchanged. | HC 398-435 |
| C13 | Call without history and without tools, run id `compact:<thread>:<exclusive start>`, usage kind `compaction`, empty answer allowed, deadline `summarize_timeout_ms(prompt)`: 120 s up to 8,000 units, linear to 480 s at 40,000. | HC 437-470, 145-153 |
| C14 | Failure when the text starts with `I hit a problem:` or `Unknown model ` (any case), or no text came: the job fails and is retried. | HC 480-494 |
| C15 | Summary over 20,000 units: `historyCompactionRetryAfterSeq = nextMessageSeq + 50` if cursor and generation are unchanged; done. | HC 495-514 |
| C16 | Save only if cursor (null-safe) and generation are unchanged: cursor = last `seq` of the batch, sealed summary, retry field null. No row changed: end without C17. | HC 516-529 |
| C17 | Then, except in a private member chat, save the summary to the effective memory service: scope `isolated`, source history with the old generation. Failures are logged. | HC 531-569 |
| C18 | After C17 read the thread again. Generation changed: purge the old generation there. | HC 571-600 |
| C19 | Still 100 or more messages open: enqueue again for the same requester. | HC 602-614 |

## Access

Job scope = the thread's space and person. Messages are read by thread id and space.

## Transactions and order

- Read everything in one short transaction, close it, call the model, then C16 as one `UPDATE … WHERE "historyCompactedUpToSeq" IS NOT DISTINCT FROM $2 AND "historyCompactionGeneration" = $3`.
- Create the space's content key before the model call (`ensure_current_key`), so a missing key does not waste it.
- C19 runs while the job still holds its key: `enqueue_after_claim`.
- C1 follows the commit that completes the run.

## Build steps

1. Repository: `load_batch`, `defer`, `advance`, `state`. 2. Handler with the model behind the existing `AgentRuntime` trait. 3. C1 beside MEM-8's J1. 4. Tests.

## Acceptance tests

Names from `history-compaction.test.ts` and its database test.

1. 99 open messages: no job; 100: a job; two runs: one row.
2. First batch `seq` 0-49, then 50-99 with the first summary escaped in the prompt; the summary is sealed and a run reads it.
3. Gap, oversized summary, empty answer, `I hit a problem: …`: cursor unchanged; which of them retries.
4. Long transcript shortened to whole messages; one message of 60,000 units with an emoji at the cut.
5. Clear while the model works: nothing is saved; clear during C17: purge of the old generation.
6. Two workers on one thread: one save, one call to the memory service.
7. Requester left the space: no call. Scripted runtime: no call, cursor unchanged.
8. Private chat: summary saved, nothing sent to the service.
9. Old rows: covered, 201 messages, gap, cleared earlier.
10. 300 open messages: the job queues itself until fewer than 100 are open.
11. Names: shared space, personal space, archived bot, deleted bot, a name with brackets.

## Traps

- Cursor null means nothing compacted; 0 means message 0 is included. `seq` starts at 0.
- Lengths are UTF-16 units, not bytes.
- The usage callback may fire several times; pass it on as for a run.

## Open points

Usage of this call is not recorded before BIL-13 connects the usage callback. Pass the kind `compaction` and the ids already; BIL-13 then charges the requester.
