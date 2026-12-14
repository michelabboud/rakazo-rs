# MOD-23 · Chat completions as each provider wants them

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-11 |
| Before the run (coordinator) | The package folder of MOD-11 (`A/`, `U/`) |
| Grade | B (772 of about 1,700 chat models use it; a wrong field makes a provider refuse every request) |
| Size | 0 procedures · about 1,000 new lines |
| Files you may create or edit | new `crates/adapters/src/models/wire/chat/{mod,compat,body,messages,thinking,reader,normalize,think_tags}.rs`; `crates/adapters/src/models/wire/mod.rs` (module line; the first protocol of MOD-11 is replaced by this one); new `crates/adapters/tests/model_wire_chat.rs` |
| Shared lines | none |

## Scope

`Protocol` of MOD-11 for `openai-completions`: compat flags, body, messages, thinking fields, cache marks, stream reader, Rakazo's normalisation, the leading `<think>` block of local servers.

Not here: everything MOD-11 lists as common. Left out on purpose, because Rakazo never uses it: grammar tools, system messages or tools added in the middle of a conversation, `service_tier`, sampling parameters of the caller.

## Today in Rust

`pi_runtime.rs::build_body` (633-648) sends `model`, `messages`, `stream`, `stream_options`, `tools`, a limit, for every provider alike. `pi_sse.rs` reads content, tool deltas, usage, finish, error. `crates/adapters/src/context.rs` may already have part of `normalize`; look for `uniqueItems` and reuse it.

## Tables

None.

## Behaviour

`C` = `A/openai-completions.js`, `N` = `packages/adapters/src/runtime/chat-completions-compat.ts`.

| Id | Rule | Source |
|---|---|---|
| C1 | Compat flags: detected from provider and base URL, then each field of the card's `compat` replaces the detected one. Port the whole table as data. `thinkingFormat: "ant-ling"` is read as `deepseek`. | `C:1186-1316` |
| C2 | `POST {base}/chat/completions`, `Authorization: Bearer {key}`. No key: allowed only when the headers have a non-empty `authorization` or `cf-aig-authorization`, else `No API key for provider: {provider}`. | `C:27-43, 471-503` |
| C3 | Body in this order: `model`, `messages`, `stream: true`, `prompt_cache_key` (only for `api.openai.com`, or mode `enabled`), `stream_options {include_usage: true}` unless unsupported, `store: false` when supported, the limit in `max_tokens` or `max_completion_tokens`, `tools`, `tool_stream: true` for `zaiToolStream`, thinking (C6), `provider` routing (C10). No `tools` but old tool calls and `requiresToolsWithToolHistory`: `tools: []`. | `C:505-690` |
| C4 | Session headers with `sendSessionAffinityHeaders`: `x-session-id` for format `openrouter`; format `openai`: `session_id`, `x-client-request-id`, `x-session-affinity`; another format: the last two. | `C:481-492` |
| C5 | Provider `github-copilot`: `X-Initiator` `user` or `agent` by the role of the last message, `Openai-Intent: conversation-edits`, `Copilot-Vision-Request: true` when a user message or a result has an image. Also for MOD-20 and MOD-21: put it in `wire/copilot.rs`. | `A/github-copilot-headers.js` |
| C6 | Thinking by `thinkingFormat`, only for reasoning models, with the level after MOD-1 C6 and the card's map: `zai`, `qwen`, `qwen-chat-template`, `chat-template`, `baseten`, `deepseek`, `openrouter`, `together`, `string-thinking`, else `reasoning_effort`. "Off" sends the mapped off value only where the source does; a map value of null means "do not send". Port each branch with its own test. | `C:563-668, 692-732` |
| C7 | Cache marks for `cacheControlFormat: anthropic`: `{"type":"ephemeral"}` on the instruction message, the last tool, and the last user, assistant or tool message with text. Text content becomes a one-part list for it. | `C:733-806` |
| C8 | Messages: instruction role `developer` only for reasoning models with `supportsDeveloperRole`, else `system`. Assistant: text as one string, `null` when empty (`""` with `requiresNonNullAssistantContent`), `tool_calls`; neither → the message is left out. Tool result: its texts joined by a line break, else `(see attached image)` or `(no tool output)`; images of all results of a step follow in one user message that starts with `Attached image(s) from tool result:`. | `C:842-1068` |
| C9 | Thinking sent back, in this order of preference: `reasoning_details`, `reasoning_opaque`, else the text in the field it came from. `requiresReasoningContentOnAssistantMessages`: `reasoning_content: ""` when absent. `requiresThinkingAsText`: as a first text part. How these are stored in `thinkingSignature` is fixed, because saved turns hold it: port `A/openai-completions-reasoning.js` in full. | `C:915-993, 1069-1089` |
| C10 | `openRouterRouting` and `zdr: true` (zero data retention) → `provider: {…}`. | `C:670-671`, `packages/adapters/src/models/endpoints/data-retention.ts:46-58` |
| C11 | Only for `https://openrouter.ai` with the paths `/api/v1/chat/completions` and `/api/v1/responses`: headers `HTTP-Referer: https://rakazo.com`, `X-OpenRouter-Title: Rakazo`, body `user` = the Rakazo user id. Never for a compatible server with another host. | `packages/adapters/src/models/endpoints/openrouter-usage.ts:7-30` |
| C12 | Tool ids of another model: with `\|` the two halves cleaned (`[^a-zA-Z0-9_-]` → `_`) and joined by `_`; above 40 characters a prefix, `_` and the first 8 characters of `shortHash`. For `openai` cut to 40. | `C:810-834`, `U/hash.js` |
| C13 | Tools: `{type:"function", function:{name, description, parameters, strict}}`; `strict: false` unless `supportsStrictMode` is false, then the field is absent. | `C:1109-1119` |
| N1 | After the body is complete: leading instruction messages are merged; two user messages in a row are merged; a plain assistant text is merged with the next assistant message; "plain" = only `role` and `content`. Joined by an empty line, or as a list of parts when one is a list. A list of only text parts becomes one string, joined by one line break. | `N:65-165` |
| N2 | Workers AI (`@cf/`, `workers-ai/`, `api.cloudflare.com`): missing assistant content is `""`. | `N:28-35, 83-90` |
| N3 | `uniqueItems` is removed from tool schemas at every depth, but not where it is a property name or data. | `N:42, 167-240` |
| S1 | Reader: first choice only; usage from the chunk, else from the choice; `finish_reason` `stop`/`end` → stop, `length` → length, `function_call`/`tool_calls` → tool use, anything else → error `Provider finish_reason: {reason}`. | `C:283-317, 1158-1179` |
| S2 | Thinking delta: the first non-empty of `reasoning_content`, `reasoning`, `reasoning_text`; `opencode-go` stores `reasoning` as `reasoning_content`. `reasoning_details` are collected and merged as in `appendOpenAIReasoningDetail`. | `C:326-366` |
| S3 | Tool call deltas are found by `index`, else by `id`; name and id may come later. | `C:229-282, 379-409` |
| S4 | Two finish reasons of OpenRouter: the native one goes into the error text; a `stop` without visible output and with an unclean native reason is the error `OpenRouter returned an empty response (native_finish_reason: {r})`. | `U/openrouter-finish-reason.js` |
| S5 | No finish reason at the end: `Stream ended without finish_reason`, or derived when the card says `supportsFinishReason: false`. | `C:420-431` |
| S6 | Compatible servers and `local`: text that starts (after white space) with `<think>` is thinking until `</think>`; blank lines after it are dropped. A possible partial tag at the end of a delta is held back. Any other text is untouched. | `packages/adapters/src/runtime/pi/stream/pi-think-tags.ts:10-75` |

## Access

As MOD-11.

## Transactions and order

None.

## Build steps

1. `compat.rs` with a table test. 2. `messages.rs`, `body.rs`, `thinking.rs`. 3. `normalize.rs`. 4. `reader.rs`, `think_tags.rs`. 5. Switch MOD-11's registry to this module and delete the old body builder.

## Acceptance tests — `model_wire_chat.rs`

1. Golden bodies, one small conversation (instruction, user with image, assistant with thinking and two calls, two results, user) for each of: `openai`, `openrouter` with `anthropic/…`, `openrouter` with another model, `deepseek`, `zai`, `together`, `xai`, `mistral`-style compatible server, `local`, Workers AI, `github-copilot`, `baseten`. The coordinator records them from the TS function; without them write them by hand from the source and say so in the report.
2. Each thinking format with off, low, high and a map value of null (C6).
3. N1: three user messages in a row; assistant text followed by an assistant call; a message with a `name` is not merged.
4. N3: a schema with a property called `uniqueItems`.
5. S3: two calls whose deltas are mixed; a server that repeats the id in every delta; one that never sends an index.
6. S2 to S4 with recorded chunks of OpenRouter; thinking stored and sent back in the next body, same bytes.
7. S6 split at every byte position of `<think>ab</think>\n\nHi`, and the text `<thinking about it`.
8. C11 not applied to `https://openrouter.ai.example.test` and to a compatible server on another host.
9. All existing runtime tests of MOD-11.

## Traps

- A field that is absent and a field that is null are different for strict servers. Build with `Map`, insert only what the rule names.
- `qwen` and `zai` send their switch also when thinking is off.
- The order of content parts with cache marks matters: only the **last** text part gets the mark.

## Open points

- `N` merges after cache marks are set (C7 makes lists). Keep this order; a merged message may then carry two marks, as in TS.
