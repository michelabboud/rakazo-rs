# TOOL-3 · The model loop that calls tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 |
| Grade | B (parallel calls, limits, outside model) |
| Size | about 1,200 new lines, about 350 moved |
| Files you may create or edit | new: `crates/adapters/src/pi_loop/{mod,transcript,wire,names,calls,budget,results,order,normalize}.rs`; edit: `crates/adapters/src/pi_runtime.rs` (keep configuration, errors and the streaming of ONE model response; move the loop out), `crates/adapters/src/agent_runtime.rs` (only the additions under "Contract") |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod pi_loop;` |

## Scope

The loop between model and tools for one turn: tool names the provider accepts, arguments, running calls of one response together or in order, results with images, limits on size and number of calls, the final text after tool work.

Not here: saving and resuming a turn and messages that arrive meanwhile (TOOL-10), `find_tool`/`use_tool` (TOOL-4), providers, backups, sign-in and usage prices (area models), what the chat shows (TOOL-9).

## Today in Rust

- `crates/adapters/src/pi_runtime.rs::run_pi` (lines 691–1163) streams one OpenAI-style response, runs its calls one after the other, feeds text results back, and handles a cut answer. Keep the streaming and the cut-answer handling; `failure_tests.rs` and the module tests stay green.
- What is wrong or missing there: the execution id is `run:name:position`, so the second response repeats ids of the first; `response` is always `Some(0)`; results are text only; calls run one by one; a result is not cut; the fixed limit of 100 calls does not exist in TS; nothing warns before a limit; the result of a paused call is lost with the turn.
- `crates/adapters/src/tools_executor.rs` has the loop guard; TOOL-9 calls it. `crates/adapters/src/pi_history.rs::initial_messages` builds the first messages.
- `AgentToolExecutionResult{kind, content, details}` and `AgentToolCompletion` in `agent_runtime.rs`.

## Contract (additions in `agent_runtime.rs`)

```rust
pub struct ToolCallOutput { pub content: Vec<AgentToolContent>, pub details: Value,
    pub is_error: bool, pub finish: ToolFinish }              // Continue | EndTurn(reply text) | Pause
// ExecuteToolCallback returns Result<ToolCallOutput, String>; memory mode wraps its Value as one text part.
// ConnectorTool gets `sequential: bool` (serde default false).
```

`pi_loop` exposes `trait ModelCall { async fn stream(&self, messages: &[TurnMessage], tools: &Value, signal) -> ModelResponse }`. `pi_runtime.rs` implements it for OpenAI-style servers; the models area adds others. The loop never builds a provider body.

`TurnMessage` is the stored TypeScript message shape (`role: "user" | "assistant" | "toolResult"`, parts `text`, `toolCall {id, name, arguments}`, `image`, fields `toolCallId`, `toolName`, `isError`, `stopReason`, `timestamp`); unknown fields are kept with `#[serde(flatten)]`. TOOL-10 saves it. `wire.rs` converts it to provider messages.

## Behaviour

TS paths are below `packages/adapters/src/runtime/pi/`.

| Id | Rule | TS |
|---|---|---|
| T3-1 | Order of the tool list sent to the model: by name, then by the JSON of the whole definition with sorted keys; schema keys sorted at every depth. The order must not depend on registration, so the provider's prompt cache keeps working. | `tools/pi-runtime-tools.ts:142-180` |
| T3-2 | A name outside `^[a-zA-Z0-9_-]+$` or longer than 64 is normalised: NFKD, combining marks removed, other runs → `_`, outer `_` removed, `connector_tool` when empty, cut to 64. Valid names are reserved first. A clash gets `_{hash}` and then `_{hash}_{n}`, n from 2; hash = FNV-1a over code points, base 36. Calls are mapped back to the original name. | `tools/pi-runtime-tools.ts:186-194, 299-346` |
| T3-3 | NFKD needs no new crate: `unicode-normalization` is in `Cargo.lock` through `rakazo-auth`. If `rakazo-adapters` cannot use it without a `Cargo.toml` change, stop and report. | — |
| T3-4 | A call with a blank name is dropped from the transcript together with its result before the next request. A result without a name takes the name of its call. | `tools/pi-tool-call-guard.ts:9-60` |
| T3-5 | Execution id: `JSON.stringify(["pi-tool", "main", rawCallId])`; `rawCallId` is the provider's id, else `"{run}:{tool}:{n}"` with `n` counting through the whole turn. An id that repeats within the turn is renamed in the transcript and keeps its provider id for this key. | `tools/pi-runtime-tools.ts:533-537`; `packages/adapters/src/runs/turn/tool-call-ids.ts` |
| T3-6 | Arguments are normalised per tool before validation, exactly as the cited function does (defaults, dropped wrong values). Values that are JSON text where an object is expected are parsed. | `tools/pi-runtime-tools.ts:405-513`; `tools/pi-runtime-tool-parameters.ts:1-230` |
| T3-7 | Invalid JSON or arguments that break the schema: an error result goes to the model, the turn goes on. | as today |
| T3-8 | Calls of one response start together when none is `sequential`. With one sequential call in the response, all calls of that response run one after the other in the order sent. | `pi-runtime-checkpoint.ts:146-153`; `tools/pi-runtime-tools.ts:398-403` |
| T3-9 | Two `message_user` calls reach the person in the order sent, also in a parallel response. `ask_user` and `request_takeover` start after the `message_user` calls before them. | `tools/pi-runtime-tools.ts:797-816` |
| T3-10 | Once a call pauses the turn, a later call of the same response does not start; a parallel call that already runs is finished and its result kept for the saved turn. | `tools/pi-runtime-tools.ts:538-544`; `pi-runtime-checkpoint.ts:113-121` |
| T3-11 | A result with `EndTurn(text)` ends the turn. `text` is the final reply, when it is not empty. No further model request. | `tools/pi-runtime-tools.ts:764-768`; `pi-runtime.ts:760-770` |
| T3-12 | Each result's text is cut to 12,000 UTF-16 units in total over all text parts, whole code points, with `…` at the cut; later text parts are left out; images stay. Exceptions, never cut here: the names in `VERBATIM_TOOL_RESULTS` and calls to servers in `verbatim_mcp_servers`. | `pi-runtime-limits.ts:70-108`; `context/runtime-context.ts` (constant) |
| T3-13 | A successful result of a tool with a `route` longer than the limit is kept in memory for the attempt and starts with a notice that names `read_tool_result`. That tool pages the kept text. Limits 1 MB per result, 4 MB per attempt, 4,096-byte pages, secrets redacted before keeping. Copy texts and rules from the cited files. The tool is listed first and only when the run has a tool with a route. | `../context/tool-result-recovery.ts`, `.prompt.ts`, `.tool-definition.ts`; `tools/pi-runtime-tools.ts:176-177, 698-716` |
| T3-14 | Image parts of a result go to the model as images when it accepts them. When it does not, the text of `pi-image-context.ts` replaces them. Only the most recent images are sent again in later requests, by the limits in that file. | `pi-image-context.ts` |
| T3-15 | `MAX_TOOL_CALLS_PER_TURN`: unset, empty or 0 means no limit; otherwise a whole number, else the worker refuses to start with the text at the cited lines. Remove `MAX_TOOL_CALLS_HARD`. | `tools/pi-runtime-tools.ts:84-93` |
| T3-16 | With a limit: fewer than 3 calls left → one automated user message `toolCallBudgetWarning(remaining, limit)`, once per turn. Calls past the limit in the same response are refused with `toolCallBudgetRefusal(limit)`, at most 5; a further response that calls tools, or a sixth refusal, stops the turn. The final text then is `toolCallBudgetExceededMessage(limit)` after the text so far. | `tools/pi-runtime-tools.ts:71-74, 905-907, 1011-1049`; `tools/tool-call-budget.prompt.ts:1-12`; `pi-runtime.ts:786-795` |
| T3-17 | `wrap_up_after_tool_calls`: checked right before a call starts, so parallel calls cannot all pass; calls past it are answered with `WRAP_UP_SKIPPED_TOOL_RESULT`. After the response that reached it the wrap-up message is sent once; another response with calls ends the turn with the stopped note (as today). | `tools/pi-runtime-tools.ts:545-551`; `pi-runtime.ts:771-785` |
| T3-18 | Text in a response that also calls tools is narration. The turn is complete only with a later response without calls. When that response has no text, the model is asked again with `SILENT_TOOL_CONTINUATION_PROMPT`, or the `allowed` form when `allow_silent_empty`, at most `MAX_SILENT_TOOL_CONTINUATIONS` times. Not after a provider error or a pause. | `pi-runtime.ts:1040-1078` (constants in the same file) |
| T3-19 | Secrets in `ask_user.detail`, also inside a `use_tool` wrapper, are redacted and the text cut to 4,000 units in the transcript itself, so no kept copy has the raw value. A detail that is not text is dropped. | `tools/pi-runtime-tools.ts:909-976` |
| T3-20 | A tool call in the event stream is `Tool{name, args, execution_id, response}`; `response` is the number of the model response in this turn, from 0, one number per response. | `tools/pi-runtime-tools.ts:558-565` |
| T3-21 | `on_tool_completed` is called after every executed call with the duration and the result or the error, and never changes the outcome. It is not called for refused or skipped calls. | `tools/pi-runtime-tools.ts:764-793` |
| T3-22 | An aborted run waits for calls that have started, writes no result message, sends no further request. | `tools/pi-runtime-tools.ts:521`; T1-25 |

## Access

None of its own; every call goes through the callback of TOOL-1.

## Transactions and order

None. Order inside a step: model response complete → checkpoint hook (TOOL-10) → calls → results into the transcript in call order → limits and automated messages → next request.

## Build steps

1. `transcript.rs`, `wire.rs`: types and conversion both ways for text, calls, results, images. Check against the bodies in the existing runtime tests.
2. Split `run_pi` into `stream_once` (implements `ModelCall`) and the loop in `pi_loop/mod.rs`. All existing tests green before you go on.
3. `names.rs` (T3-1, 2, 4), `normalize.rs` (T3-6).
4. `calls.rs`, `order.rs` (T3-5, 8, 9, 10) with `FuturesOrdered`/`join_all`, no spawned task.
5. `results.rs` (T3-12, 13, 14), `budget.rs` (T3-15, 16, 17).
6. T3-18 to T3-22.

## Acceptance tests — module tests in `pi_loop/`, with a scripted `ModelCall`

1. Two responses with one call each: different execution ids, `response` 0 and 1 (T3-5, 20).
2. Two parallel calls of 50 ms overlap; with one sequential they do not; results in call order (T3-8).
3. `message_user` ×2 and `ask_user` in one response: order kept, the question last (T3-9).
4. A pause in call 1 of 3 sequential: calls 2 and 3 never start (T3-10).
5. `EndTurn` in one of two parallel calls: no further model request, its text is final (T3-11).
6. 13,000 units in two text parts and an image: cut at 12,000, emoji at the border not split, image kept (T3-12).
7. Limit 4: warning once at 2 left, refusals, stop, exact texts (T3-16).
8. Wrap-up limit 2 with 3 parallel calls: the third is skipped (T3-17).
9. Calls, then an empty answer: asked again, then text; always empty: stops after the maximum (T3-18).
10. Name cases: invalid, too long, clash of two, clash with a valid built-in; take the cases from `tools/pi-runtime-tool-schema.test.ts` (T3-2).
11. Blank call name: next request has neither call nor result (T3-4).
12. Kept long result: notice, page 2 readable, a secret in it redacted (T3-13).
13. Memory mode and all existing runtime tests unchanged.

## Traps

- JavaScript string length is in UTF-16 units. Count with `encode_utf16`, cut on a char border.
- Some servers refuse an assistant message with `tool_calls` and `content: ""`; keep `null`, as today.
- Every assistant call needs exactly one result before the next request, also for refused and skipped calls.

## Open points

- The models area owns `pi_runtime.rs` for other providers. It must build on `ModelCall`; run this package first.
