# MOD-21 · OpenAI's responses protocol and the ChatGPT variant

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-11, MOD-8 (token of a ChatGPT account); `wire/copilot.rs` of MOD-23 |
| Before the run (coordinator) | The package folder of MOD-11 |
| Grade | B |
| Size | 0 procedures · about 850 new lines |
| Files you may create or edit | new `crates/adapters/src/models/wire/responses/{mod,body,input,reader,codex}.rs`; `crates/adapters/src/models/wire/mod.rs` (module line, two registry arms); new `crates/adapters/tests/model_wire_responses.rs` |
| Shared lines | none |

## Scope

`Protocol` for `openai-responses` (135 cards, compatible servers with protocol `responses`) and `openai-codex-responses` (10 cards, ChatGPT subscription), over SSE.

Left out on purpose: WebSocket, request compression, grammar tools, tool search and tools added in the middle, effort updates between messages, service tiers. Rakazo forces SSE in TS too (`packages/adapters/src/runtime/pi/stream/pi-runtime-stream.ts:304-308`).

## Today in Rust

Nothing for these protocols.

## Tables

None.

## Behaviour

`O` = `A/openai-responses.js`, `H` = `A/openai-responses-shared.js`, `X` = `A/openai-codex-responses.js`.

**Request, `openai-responses`**

| Id | Rule | Source |
|---|---|---|
| Q1 | `POST {base}/responses`, bearer key; missing key as MOD-23 C2. Session headers: `x-session-id` for OpenRouter; else `x-client-request-id`, and `session-id` when the format is `openai` (not for `openai-nosession`). Copilot headers. OpenRouter attribution as MOD-23 C11. | `O:42-51, 209-242` |
| Q2 | Body: `model`, `input`, `stream: true`, `store: false`, `prompt_cache_key` (session id cut to 64; not for retention `none` or mode `disabled`), `max_output_tokens` at least 16 when supported, `tools`, `reasoning`, `include`. | `O:243-309` |
| Q3 | Retention `long`: `prompt_cache_retention: "24h"` when supported and no explicit mode; with `supportsExplicitPromptCacheMode` `prompt_cache_options: {"ttl":"30m"}`; `none` with that mode: `{"mode":"explicit"}`. | `O:91-104` |
| Q4 | Thinking on: `reasoning: {effort: mapped or the level, summary: "auto"}` and `include: ["reasoning.encrypted_content"]`. Off: `reasoning: {effort: mapped off or "none"}`, but nothing for `github-copilot` or when the map has `off: null`. `xai` always gets `include`. | `O:282-302` |
| Q5 | A key that does not start with `sk-`, sent by provider `openai` to `https://api.openai.com/v1`: without the two retention fields and `max_output_tokens`. | `O:22-31, 257-273` |
| Q6 | Instruction: first input item, role `developer` for reasoning models unless `supportsDeveloperRole` is false, else `system`. | `H:189, 195-215` |
| Q7 | User: `{"role":"user","content":[input_text, input_image]}`, image as data URL with `detail: "auto"`. | `H:216-244` |
| Q8 | Assistant: for each part in order: stored reasoning item (the JSON in `thinkingSignature`) as it is; text as `message` with `output_text`, `status: "completed"`, its stored id and phase (`textSignature`), else `msg_pi_{n}`; an id above 64 characters becomes `msg_` + `shortHash`; calls as `function_call` with `call_id`, `name`, `arguments` as JSON text, and `id` only when the same model made it and it starts with `fc_`. | `H:245-334` |
| Q9 | Results: `function_call_output` with `call_id` and text; with images a list (`convertToolResultOutput`). | `H:1-60, 335-352` |
| Q10 | Ids are stored as `{call_id}\|{item id}`. From another model: each half cleaned (`[^a-zA-Z0-9_-]` → `_`, 64, no `_` at the end), the item id of another provider becomes `fc_` + `shortHash`. | `H:104-127` |
| Q11 | Tools: `{type:"function", name, description, parameters, strict}`; `strict: false`, for the ChatGPT variant `null`; absent when strict mode is not supported. | `H:363-396`, `X:402-410` |

**ChatGPT variant**

| Id | Rule | Source |
|---|---|---|
| X1 | Address: base, default `https://chatgpt.com/backend-api`, without `/` at the end; ends in `/codex/responses` → as is; in `/codex` → `/responses`; else `/codex/responses`. | `X:473-481` |
| X2 | Headers: bearer token; `chatgpt-account-id` from the token's claims, else `Failed to extract accountId from token`; `OpenAI-Beta: responses=experimental`; `accept: text/event-stream`; `session-id` and `x-client-request-id`. | `X:1262-1309` |
| X3 | `x-openai-internal-codex-residency` from the claim `chatgpt_compute_residency`, read from the token **at sending time**, unless the caller set the header; empty or `no_constraint` → not sent. | `packages/adapters/src/runtime/pi/stream/pi-runtime-stream.ts:274-326`, `packages/adapters/src/runtime/pi/models/model-auth-resolution.ts:251-267` |
| X4 | Body: as Q2 with `text: {verbosity: "low"}`, `include: ["reasoning.encrypted_content"]` always, `tool_choice: "auto"`, `parallel_tool_calls: true`, `max_output_tokens` at least 16 when supported; off → `reasoning.effort` = mapped off or `none`. | `X:411-446` |
| X5 | Events `response.done` and `response.incomplete` count as `response.completed`; an unknown status is read as missing. `error`: `Codex error: {message or code}`; `response.failed`: its message, else `Codex response failed`. | `X:539-593` |
| X6 | Refusals: codes `usage_limit_reached`, `usage_not_included`, `rate_limit_exceeded` or status 429 → `You have hit your ChatGPT usage limit ({plan} plan). Try again in ~{n} min.`, the parts only when known. Such an error is not repeated. | `X:1240-1261, 320-328` |

**Reader**

| Id | Rule | Source |
|---|---|---|
| R1 | Items by `output_index`: reasoning, message, function_call. `output_item.done` is the truth: its text, arguments and reasoning item replace what the deltas gave. The whole reasoning item is stored as JSON in `thinkingSignature`; `encrypted_content` missing there is filled from the final response. | `H:408-510, 557-710` |
| R2 | Deltas: `reasoning_summary_text`, `reasoning_text` (thinking; an empty line after each summary part), `output_text` and `refusal` (text), `function_call_arguments`. | `H:565-640` |
| R3 | End: `response.completed` or `response.incomplete`. Status completed → stop, or tool use when there are calls; incomplete with `max_output_tokens` → length; other incomplete → error `Response incomplete: {reason}`; an open call at the end → `OpenAI Responses stream completed with an unfinished tool call: {name} ({id})`; no end event → `OpenAI Responses stream ended before a terminal response event`. | `H:512-556, 711-741` and its `mapStopReason` |
| R4 | `error` event: `Error Code {code}: {message}`; `response.failed`: `{code}: {message}`, else `incomplete: {reason}`, else `Unknown error (no error details in response)`. | `H:714-728` |
| R5 | Two ChatGPT limit codes get a second line with the address or hint of the source. | `O:17-19, 179-189` |

## Access

As MOD-11. The token's claims are read without checking the signature; they only choose headers.

## Transactions and order

None. MOD-12 refreshes a rejected token through MOD-8; nothing here does.

## Build steps

1. `input.rs` (Q6 to Q11). 2. `body.rs`. 3. `reader.rs`. 4. `codex.rs` (X). 5. Registry arms.

## Acceptance tests — `model_wire_responses.rs`

1. Golden bodies of the conversation of MOD-23 test 1 for `openai`, `xai`, `openrouter`, a compatible server, `github-copilot`, the ChatGPT variant; each with thinking on and off.
2. Recorded stream with reasoning, text and two parallel calls whose deltas are mixed: stored message; the next body has the reasoning item unchanged, with `encrypted_content`.
3. The same history sent to another model of the same provider: no reasoning items, no `fc_` ids; to another provider: ids by Q10.
4. `response.incomplete` by limit → length; by `content_filter` → error text.
5. Arguments only in `function_call_arguments.done`; arguments only in the item.
6. X1 with four addresses; X3 with a token with, without, and with an empty claim, and after the token changed.
7. X6: 429 with plan and `resets_at`: text, one request only.
8. Usage: cached and written tokens are taken out of the input.
9. Q5: which fields are missing.
10. Stream cut after text: error, partial text kept.

## Traps

- `store: false` and stored reasoning belong together: without `encrypted_content` the next request is refused.
- A reasoning item must be followed by its message or call. MOD-11 W11 drops whole errored answers for this reason; do not save half of one.
- `arguments` is JSON **text** here and an object in the stored call. Keep key order when writing it (`preserve_order` is not on: compare as JSON in tests).

## Open points

- `supportsMidConvoEffort` cards send the effort in `configuration_update` items in TS, to keep the prompt cache when the level changes. Here it is sent in `reasoning.effort`; the answer is the same, a changed level costs one cache miss.
