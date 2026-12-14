# MOD-20 · Anthropic's messages protocol

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-11; `wire/copilot.rs` of MOD-23 (if MOD-23 is not merged, create the file here with its rule C5) |
| Before the run (coordinator) | The package folder of MOD-11. |
| Grade | B (second largest group: 426 cards, and compatible servers with protocol `anthropic-messages`) |
| Size | 0 procedures · about 800 new lines |
| Files you may create or edit | new `crates/adapters/src/models/wire/anthropic/{mod,body,messages,tools,reader}.rs`; `crates/adapters/src/models/wire/mod.rs` (module line, one registry arm); new `crates/adapters/tests/model_wire_anthropic.rs` |
| Shared lines | none |

## Scope

`Protocol` for `anthropic-messages`. Left out on purpose, with no loss of function: message threads, tools added or removed in the middle, effort markers between messages, server-side fallback models, workload federation. Rakazo sends the whole conversation and the whole tool list each time, and has its own backups (MOD-12).

## Today in Rust

Nothing for this protocol.

## Tables

None.

## Behaviour

`M` = `A/anthropic-messages.js`.

| Id | Rule | Source |
|---|---|---|
| P1 | `POST {base}/v1/messages`. For a compatible server a trailing `/v1` of the stored address is removed first. Headers: `x-api-key`, `anthropic-version: 2023-06-01`, `accept: application/json`, `content-type`. Provider `github-copilot`: `Authorization: Bearer` instead of the key header, plus MOD-23 C5. `sendSessionAffinityHeaders`: `x-session-id` for OpenRouter, else `x-session-affinity`. | `M:877-944`, `packages/adapters/src/runtime/pi/models/pi-openai-compatible-provider.ts:176-180` |
| P2 | `anthropic-beta`: a value in the card's or connection's headers replaces everything; an explicit null sends none. Else: `fine-grained-tool-streaming-2025-05-14` when there are tools and the card has `supportsEagerToolInputStreaming: false`; `interleaved-thinking-2025-05-14` for budget thinking (P5); `thinking-binding-controls-2026-08-01` for P6. Joined by commas, no doubles, no empty header. | `M:946-985` |
| P3 | Body: `model`, `messages`, `max_tokens`, `stream: true`, `system` as a list of one text block, `tools`, `thinking`, `output_config`, and `provider` when zero data retention is on. No temperature. | `M:1017-1128`, `packages/adapters/src/models/endpoints/data-retention.ts:64-89` |
| P4 | Cache marks `{"type":"ephemeral"}` (with `"ttl":"1h"` for `long` when supported; none for `none`): system block, last tool (unless `supportsCacheControlOnTools` is false), last block of the last message when that is a user message and the block is text, image or tool result. | `M:38-48, 1041-1069, 1319-1343` |
| P5 | Thinking on, card without `forceAdaptiveThinking`: `{"type":"enabled","budget_tokens":b,"display":"summarized"}`. `max_tokens` = min(limit + budget, card maximum), fitted to the window (MOD-11 W8); `b` = budget, at most `max_tokens` − 1,024, and 1,024 when that gives 0. | `M:839-873, 1101-1108`, `A/simple-options.js:78-87` |
| P6 | Thinking on with `forceAdaptiveThinking`: `{"type":"adaptive","display":"summarized"}` and `output_config.effort`: the card's map, else minimal and low → `low`, `medium`, `high`, anything else `high`. With `supportsMidConvoEffort` also `"block_binding":{"prefix_mismatch_behavior":"drop_block"}`. **Differs from TS**, which fixes the top effort to `low` and sends markers between messages; here the chosen effort is sent at the top. | `M:823-838, 1077-1099` |
| P7 | Thinking off: `{"type":"disabled"}` for a reasoning model, but nothing when the card's map has `off: null`. | `M:1007, 1072-1076` |
| P8 | Strict tools: only when the card has `supportsStrictTools` and the tool's schema has none of the unsupported keywords. Rakazo's tools do not ask for strict mode; send no `strict`. Each tool: `name`, `description`, `eager_input_streaming: true` when supported, `input_schema` with `type: object`, `properties`, `required`, and `additionalProperties`, `$schema`, `$defs`, `definitions` when present. | `M:1366-1436` |
| P9 | A signed-in Claude account (provider `anthropic`, key contains `sk-ant-oat`): `Authorization: Bearer` instead of `x-api-key`, and `oauth-2025-04-20` at the front of the beta names of P2. A replaced or null `anthropic-beta` (P2) applies here as well. Everything else is the request of P1 to P8: `User-Agent: rakazo` (MOD-11 W17), Rakazo's own system text, Rakazo's own tool names. | `M:874-909`, only the bearer header |
| P9b | **Not built.** The package also presents such a request as another program: its user agent, `x-app`, the beta name `claude-code-20250219`, a first system block and changed tool names. Add none of these, also not behind a switch. If the provider refuses the request of P9, the error goes to the person as every other one (MOD-24). | `M:49-84, 896-906, 1027-1042` |
| T1 | User message: a string, or blocks; empty text is left out; a message without blocks is left out. Image: `{"type":"image","source":{"type":"base64","media_type","data"}}`. | `M:85-94, 1187-1220` |
| T2 | Assistant: text blocks with content; thinking with its signature; redacted thinking as `{"type":"redacted_thinking","data"}`; thinking without signature: as text, or with `signature: ""` when the card has `allowEmptySignature`; calls as `tool_use` with `input` an object. | `M:1222-1292` |
| T3 | Results: all results of a step in one user message, `{"type":"tool_result","tool_use_id","content","is_error"}`. Text only → one string joined by line breaks; with images → blocks, and `(see attached image)` first when there is no text. | `M:95-123, 1134-1141, 1293-1315` |
| T4 | An **error** result with images: the images are replaced by `(image attached after the tool results)` and follow after all results as text `Images from the error result of tool call {id} ({tool}):` and the images. | `A/transform-messages.js:1-40`, `M:1298-1306` |
| T5 | Tool ids of other models: `[^a-zA-Z0-9_-]` → `_`, cut to 64. | `M:1131-1133` |
| R1 | Events by `index`: `message_start` (id, usage), `content_block_start` (text, thinking, redacted_thinking, tool_use), `content_block_delta` (text, thinking, input_json, signature), `content_block_stop`, `message_delta`, `message_stop`, `ping` ignored. An unknown block or event is ignored. Redacted thinking is stored with the text `[Reasoning redacted]` and `redacted: true`. | `M:560-732` |
| R2 | Usage: `message_start` first; a field in `message_delta` replaces the earlier one only when it is present. | `M:746-771` |
| R3 | Stop: `end_turn`, `pause_turn`, `stop_sequence` → stop; `max_tokens` → length; `tool_use` → tool use; `refusal` → error with the explanation, else `The model refused to complete the request`; `sensitive` → error `Provider stopped with: sensitive`; else `Unhandled stop reason: {r}`. | `M:1437-1460` |
| R4 | Event `error` or a body with `error`: its text is the error. No stop reason at the end: `Anthropic stream ended without a stop reason`. | `M:785-790` |

## Access

As MOD-11.

## Transactions and order

None.

## Build steps

1. `messages.rs` (T) and `tools.rs`. 2. `body.rs` (P). 3. `reader.rs` (R). 4. Registry arm.

## Acceptance tests — `model_wire_anthropic.rs`

1. Golden bodies of the conversation of MOD-23 test 1 for: `anthropic` with budget thinking, with adaptive thinking, thinking off, off with `off: null`, OpenRouter with zero data retention, a compatible server, `github-copilot`.
2. P5 as a table: limit 4,096, 32,768 and card maximum 8,192; budget never leaves less than 1,024.
3. Address `http://h/v1`, `http://h/v1/`, `http://h/proxy/v1`: the request goes to `/v1/messages` and `/proxy/v1/messages`.
4. Two results, one an error with an image: T4 order.
5. A recorded stream with thinking, signature, text and two calls: stored message and usage; the next body sends thinking and signature back unchanged.
6. Cached and written tokens in `message_start`, output in `message_delta`: U2 of MOD-11, one-hour writes apart.
7. `refusal`, a stream cut in the middle, an `overloaded_error` event after text.
8. A connection header `anthropic-beta: x` replaces the list.
9. Signed-in key (made-up, `sk-ant-oat…`): the request has the bearer header, no `x-api-key`, `oauth-2025-04-20` in `anthropic-beta`, and `User-Agent: rakazo`. Body, tool names and system text are byte for byte those of an API key. The text of P9b is nowhere in headers or body. The provider answers 401 or 403: the error is shown, no second request in another form. (P9, P9b)

## Traps

- Thinking blocks must be sent back unchanged and before the calls of the same message, or the provider refuses the step.
- `input` must be an object, also for a call without arguments (`{}`).
- The last message may be an assistant message after a cut answer: then no cache mark is set on it.

## Open points

- **P9b** is with the owner: whether Rakazo may present itself as another program is a question of the provider's terms, not of code. Until there is an answer it is not built.
- Nobody has tried whether the provider accepts P9 as planned. One call with a real account, made by the owner, shows it. If it is refused, signed-in Claude accounts do not work in runs; API keys are not affected.
