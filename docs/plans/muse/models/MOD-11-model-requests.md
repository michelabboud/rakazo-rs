# MOD-11 · One frame for every model request: sending, reading, time limits, usage

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-3 (`trait ModelCall`, `pi_loop`), MOD-1, MOD-2 (`ModelHttp::send`), MOD-10 |
| Before the run (coordinator) | Put the unpacked npm package `@earendil-works/pi-ai` 1.7.0 in a read-only folder **outside** the repository and give its path to the executor. `A/` and `U/` below are its `dist/api/` and `dist/utils/`. Do the same for MOD-20 to MOD-23. |
| Grade | B (outside calls, cancelling, money depends on the counts) |
| Size | 0 procedures · about 1,250 new lines, about 300 moved |
| Files you may create or edit | new `crates/adapters/src/models/wire/{mod,request,sse,timing,retry,transcript,usage,errors,trial,pacer}.rs`; new `crates/adapters/src/models/usage_lookup.rs`; `crates/adapters/src/models/mod.rs` (module line); edit `crates/adapters/src/pi_runtime.rs` (its request and stream code moves behind this frame), `crates/adapters/src/pi_sse.rs` (only to share its byte reader); new `crates/adapters/tests/model_wire.rs` |
| Shared lines | none |

## Scope

The part that is the same for all protocols: choosing the protocol, preparing the transcript, the HTTP request, time limits, repeats, the SSE reader, errors, usage counts and cost, the local pacer, and the one trial call of MOD-6. The present OpenAI-style request becomes the first protocol behind it, unchanged.

Not here: the details of each protocol (MOD-20, 21, 22, 23), backups and repeats after output began (MOD-12), holds and receipts (BIL-13), the loop (TOOL-3).

## Today in Rust

- `pi_runtime.rs`: `build_body` (633), `PiRuntimeConfig` (102), streaming inside `run_pi`, `map_usage` (511), `classify_failure` (379), `sanitize_provider_text` (435). `pi_sse.rs`: byte reader and parser for chat completions. Reuse all of it.
- `pi_sse.rs` drops the text of thinking. TOOL-10 saves thinking parts and the next request must send them back. This package keeps the text inside the response message; the event for the chat stays without text.
- `AgentUsage`, `ModelCallObserver`, `ModelCallInfo` exist in `agent_runtime.rs:35, 219`.

## Contract

```rust
pub trait Protocol: Send + Sync {                       // one per ModelApi
    fn body(&self, call: &PreparedCall) -> Result<Value, WireError>;
    fn path(&self, call: &PreparedCall) -> String;
    fn headers(&self, call: &PreparedCall) -> Vec<(String, String)>;
    fn reader(&self, call: &PreparedCall) -> Box<dyn EventReader>;   // one SSE event -> Vec<Piece>
}
pub enum Piece { Text(String), Thinking(String), ToolStart{..}, ToolArgs{..}, ToolEnd{..}, Replay(..), Stop{..}, Usage(Value), RequestId(String) }
pub struct PreparedCall { card: ModelCard, key: Option<Secret>, messages, tools, level, max_output, session_id, cache, headers, user_id }
pub struct ProtocolModelCall { .. }                     // implements TOOL-3's ModelCall
pub fn protocol_for(api: &ModelApi) -> Option<&'static dyn Protocol>;
```

`ModelResponse` of TOOL-3 gets: the stored message, `usage: AgentUsage`, `provider_request_id`, `request_sent: bool`, `stop` and, on failure, `WireError { text, status, headers_seen, after_output }`. If TOOL-3 named these otherwise, keep its names and add what is missing.

A message part `{"type":"thinking","thinking","thinkingSignature"?,"redacted"?}` and the fields `textSignature` on text and `thoughtSignature` on tool calls are kept exactly as TS stores them, with `api`, `provider`, `model`, `usage`, `stopReason`, `responseId` on each assistant message.

## Tables

None.

## Behaviour

`R/` = `packages/adapters/src/runtime/pi/`.

| Id | Rule | Source |
|---|---|---|
| W1 | Protocol by the card: `openai-completions`, `openai-responses`, `openai-codex-responses`, `anthropic-messages`, `google-generative-ai`. Any other: kind "model", `This model provider is not available on this server yet.` Until MOD-20 to 22 are merged the same text answers for theirs. | — |
| W2 | Compatible server: the card is built from the settings with `openAiCompatibleModel`; protocol `chat-completions` (default), `responses` or `anthropic-messages`; no `store`, no developer role, effort only for a reasoning model, level map for off = `none`; output default 4,096, for a reasoning model 32,768; window 262,144. | `R/models/pi-openai-compatible-provider.ts:102-180` |
| W3 | All requests go through `ModelHttp::send` of MOD-2 with the policy of the connection. The providers' own fixed addresses also go through it; its private-address rules apply to member addresses only. Header order: protocol, card, connection; the connection wins. | same file `:182-233` |
| W4 | Session id: `{threadId}:{botId}`, for a helper `{threadId}:{botId}:{agentId}`. Sent by the protocols as cache key, cut to 64 characters. Providers `opencode` and `opencode-go`: headers `x-opencode-session` (session id, or a random uuid when empty) and `x-opencode-client: rakazo`, unless set by the caller. | `R/stream/pi-runtime-stream.ts:26-33, 328-341` |
| W5 | Limits from the environment: wait for headers `MODEL_STREAM_TIMEOUT_MS` 120,000 (1,000 to 2^31−1), connect `MODEL_CONNECT_TIMEOUT_MS` 30,000 (1,000 to 300,000), silence `MODEL_STREAM_IDLE_TIMEOUT_MS` 180,000 (0 = off), repeats `MODEL_STREAM_MAX_RETRIES` 1 (0 to 5). A value that is no whole number or out of range: the default. | `R/pi-runtime-limits.ts:7-68` |
| W6 | No headers in time → `Model request timed out`. The silence limit starts with the headers of a 2xx answer and again with each event; when it fires: `Model stream idle timeout`. Reading the body of an error answer is bounded by the same time, with the same text. | `R/stream/pi-runtime-stream.ts:51-228` |
| W7 | Repeats happen only before a 2xx answer. Header `x-should-retry` `true`/`false` decides; else no status, 408, 409, 429 and 500 and above. Wait: `retry-after-ms`, else `retry-after` (seconds or date), else `min(0.5·2^n, 8)` s less up to 25 %. A wait above 60 s: no repeat, `Server requested {n}s retry delay (max: 60s). {text}`. The wait ends at once on cancel. No repeat at all with an observer, or when MOD-12 says so. | `U/provider-retry.js` |
| W8 | Output limit of a request: MOD-10 M6, then fitted to the window: input estimate `i`, margin `max(4096, ceil(0.15·i))`, room = window − i − margin; when room < 32,768 then `min(32768, window − i − 4096)`; result `min(limit, max(1, room))`. | `A/simple-options.js:3-23` |
| W9 | Input estimate: the last good assistant message's reported total plus the estimate of what follows; without one everything: characters in UTF-16 units ÷ 3.5 rounded up per message, an image is 4,800 characters. If `crates/adapters/src/context.rs` has this function, use it. | `U/estimate.js` |
| W10 | Thinking budgets for protocols that take a number: minimal 1,024, low 2,048, medium 8,192, high and above 16,384; 1,024 tokens stay for the answer. | `A/simple-options.js:58-87` |
| W11 | Transcript, before any protocol: thinking parts of another provider, protocol or model are dropped, also `thoughtSignature`; empty thinking without a signature is dropped; tool call ids are rewritten only for calls of another model, results follow; assistant messages that ended in `error` or `aborted` are left out; a call without a result gets an error result `No result provided`, before the next user or assistant message and at the end. | `A/transform-messages.js:60-213` |
| W12 | Images for a model without image input: `(image omitted: model does not support images)` in a user message, `(tool image omitted: model does not support images)` in a result; once per run of images. | `A/transform-messages.js:1-58` |
| W13 | Lone halves of UTF-16 pairs cannot occur in Rust strings; JSON read from the provider must replace `\ud800`-style escapes instead of failing. | `U/sanitize-unicode.js` |
| W14 | Tool arguments: the full text is parsed once at the end. No valid JSON object: the call is marked as malformed and handled by TOOL-3 T3-7 and MOD-12; the raw text is kept. | `U/streaming-json.js:410-454` |
| W15 | Error text: `{status}: {body}` with at most 4,000 characters of the body, the parsed message of the body when there is one. A transport error keeps the deepest cause. Then `sanitize_provider_text` with all secrets of the run. | `U/error-body.js` |
| W16 | Bare transport error to `local` or a compatible server: one `GET {base}/models`, 8 s, no redirect, then a line is added: `Checked again from inside Rakazo: the server answered with response code {n}.`, `… no answer within 8 seconds.`, `… the server answered with a redirect.` or `… the request failed ({reason}).` Not when an answer, a status or a JSON body was seen, and not when the run was cancelled. | `R/models/pi-model-server-check.ts:19-110` |
| W17 | The card's static headers are sent. The browser and runtime identity headers of the package are not; `User-Agent: rakazo`. | — |

**Usage.** One `AgentUsage` for every request that was sent, also a failed one.

| Id | Rule | Source |
|---|---|---|
| U1 | Counts are taken from the raw events, not from the protocol's message. A field counts as reported only when it is a whole number ≥ 0. Not reported → null, never 0. | `R/usage/pi-usage.ts:45-77, 163-249` |
| U2 | Input: `prompt_tokens`, else `input_tokens`. When the prompt count includes cache (`prompt_tokens` present, an event with `response`, or `input_tokens_details`), cached reads and writes are subtracted, at least 0. Reads: `prompt_tokens_details.cached_tokens`, `input_tokens_details.cached_tokens`, `prompt_cache_hit_tokens`, `cached_tokens`, else `cache_read_input_tokens`. Writes: `cache_write_tokens` of either details object, else `cache_creation_input_tokens`; `cache_creation.ephemeral_1h_input_tokens` apart. Reasoning: `reasoning_tokens` of either output details object. | same `:186-245` |
| U3 | Total: reported, else the sum when all four buckets are known. | `:66-77` |
| U4 | Cost given by the provider: `usage.cost` plus, when `is_byok` is true, `cost_details.upstream_inference_cost` (missing then → no cost); else `cost.total` of the event, its `response` or `message`, unless `byok` is true. Source `provider-reported`, no pricing version. | `:213-237` |
| U5 | Otherwise the card's price (MOD-1 C7) when a rate is above 0, input and output are known, and cache counts are known or their rate is 0 (a missing read is fine when the prompt count includes cache): `pi-catalog-estimate`, version `pi-ai-1.3.0`. Keep this text although the package is newer: stored rows compare with it. | `:78-124` |
| U6 | Refused before generating: status 400, 401, 402, 403, 404, 405, 406, 413, 415, 422 or 429 without an event stream → all counts 0, cost 0, `provider-rejection`, source `provider-rejected`. | `:279-285` |
| U7 | `local` without a provider cost: cost 0, `free-endpoint`. Everything else unknown: cost null. Source: `provider-reported-via-pi` when a field was reported, else `pi-normalized`. | `:91-124` |
| U8 | Request id: header `x-generation-id`, else the first event id (`response.id`, `message.id`, `id`), 1 to 256 characters, once. | `:147-174, 276-278` |
| U9 | `request_sent` is false only when the connection failed without a cancel. | `:266-275` |
| U10 | `operation_kind` is `retrieval` when the request answers results of `search_history` or `read_history`, or the response calls one. Port the function. | `:351-366` |
| U11 | Exactly one `AgentRuntimeEvent::Usage` per request, with a new `callId`, provider and model of the card, before the response is handed to the loop. A cancelled run still emits it. | `:400-419, 606-680` |

**Others**

| Id | Rule | Source |
|---|---|---|
| O1 | Pacer, only for `local` and only with `RAKAZO_LOCAL_TOKENS_PER_MINUTE`: a 60 s window per provider and address, the estimate corrected by past reports (factor 0.5 to 3), slack 50 ms, a request larger than the limit waits for an empty window; a refused request frees its share. The value is checked at start: `RAKAZO_LOCAL_TOKENS_PER_MINUTE must be a positive integer, received "{raw}"`. | `packages/adapters/src/models/endpoints/token-pacer.ts:12-135` |
| O2 | `trial_call(card, key, policy) -> Result<(), TrialRefusal>` for MOD-6 C5 and MOD-9 U2: their texts, output 1,024, one tool `noop`, no repeat, 15 s; success = 2xx headers, then the body is dropped. | MOD-6 C5 |
| O3 | The real cost of a past call, for BIL-13 S6, in `models/usage_lookup.rs`: `pub struct ProviderUsageLookup`, `pub fn provider(&self) -> &'static str`, `pub async fn lookup(&self, request_id: &str) -> Result<Option<AgentUsage>, String>`. BIL-13's `trait UsageLookup` is in `crates/db`, which does not know this crate: the worker connects the two in a few lines (BIL-13's `sweep.rs`). For `openrouter`: `GET https://openrouter.ai/api/v1/generation?id=…` with `Authorization: Bearer`, no redirect, 5 s, 64 KiB. An id that is not `^gen-[0-9A-Za-z-]{1,124}$`, or 404 → `None`. Other status → `OpenRouter usage lookup failed ({status}): {at most 200 printable characters of the message}`. Another id in the answer → `Provider returned a different generation`. `total_cost` null, or `is_byok` without `upstream_inference_cost` → `None`. | `packages/adapters/src/models/endpoints/openrouter-usage.ts:32-115` |
| O5 | Its result: cost = `total_cost` + (own key: `upstream_inference_cost`, else 0); input = prompt − cached, at least 0; total = prompt + completion; cached, completion, reasoning as given, missing → null; `costSource` `provider-reported`, `usageSource` `provider-reconciled`. | same `:95-114` |
| O6 | `deployment_usage_lookup(env)`: one for the server's own provider when it has a lookup (only `openrouter`) and its key is set, else none. `lookup_for(provider, key)` for an offering's key; BIL-13 passes the key. | `packages/adapters/src/models/deployment-model.ts:71-74`, `packages/adapters/src/models/credits/model-credit-reconciler.ts:188-189` |
| O4 | `cache_retention`: `short` when nothing was asked for and the protocol is one of the two OpenAI ones or Anthropic's; a mode the card does not support: `Unsupported prompt-cache retention mode. Omit retentionMode to use cache timing predictions only.` | `R/usage/pi-cache-retention.ts:7-60` |

## Access

None. Key and address come from MOD-10. A key appears only in the request header: no `Debug` on `PreparedCall.key`, no body in a log.

## Transactions and order

No database. Per request: cancelled? → prepare → pace (O1) → observer `before_call` → cancelled? → send → headers → events → usage → observer `after_call` → `Usage` event → response.

## Build steps

1. `sse.rs`, `timing.rs`, `retry.rs` with a paused tokio clock. 2. `transcript.rs` (W11, W12). 3. `usage.rs` (U) as pure functions over the raw events. 4. `request.rs`, `errors.rs`; move the present chat-completions code behind `Protocol`; every existing runtime test stays green. 5. `trial.rs`, `pacer.rs`, lookup.

## Acceptance tests — `crates/adapters/tests/model_wire.rs`, local server

1. Headers after the limit → text of W6; silence after headers → the other text; slow but steady events for longer than both limits → no error.
2. 429 with `retry-after: 1`, then 200: two requests, one second apart. `x-should-retry: false` with 500: one request. `retry-after: 90`: no repeat, text. 500 after the first event: no repeat.
3. Cancel during a wait, before headers, and during events: ends within 100 ms, one usage event only when a request was sent.
4. W8 as a table with windows 8,000, 32,768, 200,000 and inputs of 10, 60 and 98 percent.
5. W11: a saved turn with two open calls, an errored answer, thinking of another model; compare the next body with a golden file.
6. U2 with the recorded usage objects in `packages/adapters/src/runtime/pi/usage/pi-usage.test.ts`: same counts, cost and source for each.
7. Refused 429 → cost 0; 503 → cost null; connection refused → `request_sent` false.
8. An SSE event of 300 KB split at every byte position of a multi-byte character; CRLF; comment lines; two `data:` lines.
9. W16: server closes the connection, then answers `/models` with 200 → the added line; a 500 with JSON body → no line.
10. O1 with a fake clock; a limit of `abc` fails at start.
11. A key echoed in an error body never reaches the returned text.
12. O2: 200 with an endless body returns at once and closes the connection; 401 → refusal of kind auth.
13. O3 to O5 with a local server: full answer, own key with and without upstream cost, other id, 404, 500 with text, 70 KB, redirect; an id such as `msg_1` sends nothing.

## Traps

- "Missing" and 0 are different for money: do not use `unwrap_or(0)` in `usage.rs`.
- The first chunk of chat completions and of `response.created` has an id; `x-generation-id` must win when both exist.
- A stream may end without its last event. That is an error, not an empty answer.
- `retry-after` may be a date; a date in the past is a wait of 0.

## Open points

- Bedrock, Vertex, Azure, Mistral and `pi-messages` (324 of about 1,700 chat cards) are in no package. They need request signing or other clients; decide separately.
- Private certificate authorities (`NODE_EXTRA_CA_CERTS`) are not read by the Rust client.
