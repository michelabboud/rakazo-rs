# MOD-22 · Google's generative language protocol

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-11 |
| Before the run (coordinator) | The package folder of MOD-11, and one recorded answer of `streamGenerateContent` with thinking and a call (a key is needed; only the body is given to the executor) |
| Grade | B |
| Size | 0 procedures · about 550 new lines |
| Files you may create or edit | new `crates/adapters/src/models/wire/google/{mod,body,contents,thinking,reader}.rs`; `crates/adapters/src/models/wire/mod.rs` (module line, one registry arm); new `crates/adapters/tests/model_wire_google.rs` |
| Shared lines | none |

## Scope

`Protocol` for `google-generative-ai` (34 cards). Vertex uses the same conversion but another address and sign-in; it is not built (MOD-11 W1).

## Today in Rust

Nothing for this protocol.

## Tables

None.

## Behaviour

`G` = `A/google-generative-ai.js`, `S` = `A/google-shared.js`.

| Id | Rule | Source |
|---|---|---|
| G1 | `POST {base}/models/{id}:streamGenerateContent?alt=sse`; base from the card (it has the version path). Key only in the header `x-goog-api-key`, never in the address. Missing key: `No API key for provider: {provider}`. | `G:36-39, 270-283` (the SDK builds the address) |
| G2 | Body: `contents`; `systemInstruction` as content with one text part; `tools`; `toolConfig` (G8); `generationConfig` with `maxOutputTokens` and `thinkingConfig`. | `G:284-338` |
| G3 | Roles `user` and `model`. Text `{text}`, image `{inlineData:{mimeType,data}}`. Empty text without a signature is left out, so is an empty message. | `S:198-227, 228-245` |
| G4 | Thinking of the same provider and model: `{thought: true, text, thoughtSignature?}`. A signature is sent only when it is valid base64 (length a multiple of 4) and comes from the same provider and model. | `S:148-161, 246-269` |
| G5 | Calls `{functionCall:{name,args,id?}, thoughtSignature?}`; results `{functionResponse:{name, response:{output}` or `{error}, id?, parts?}}`. `id` only for models `claude-…`, `gpt-oss-…` and Gemini 3 and above; cleaned and cut to 64. All results of a step are parts of one user content. | `S:165-197, 270-331` |
| G6 | Result images: Gemini 3 and above and models that are not Gemini: inside `functionResponse.parts`; older Gemini: a user content after it, first part `Tool result image:`. A result with images only: `(see attached image)`. | `S:178-184, 294-339` |
| G7 | For model ids that contain `gemini`: the first call of each `model` content without a signature gets `thoughtSignature: "skip_thought_signature_validator"`. Later calls of the same content stay as they are. | `packages/adapters/src/models/endpoints/google-tool-history.ts:6-41` |
| G8 | Tools: one entry `functionDeclarations` with `name`, `description`, `parametersJsonSchema`. A `const` that is text or number becomes a one-value `enum`, at every depth, not for property names. Without strict tools no `toolConfig`. | `S:400-449, 471-480` |
| G9 | Thinking by level (Gemini 3 pro and flash, Gemini 4 and above, `gemini-flash-latest`, `gemini-flash-lite-latest`, Gemma 4): `{includeThoughts: true, thinkingLevel: "LOW" …}` from the card's map. Others by budget: table per model family, else −1. | `S:20-101`, `G:236-269, 313-322` |
| G10 | Thinking off on a reasoning model: `thinkingBudget: 0`; for level models the lowest level the card allows when "off" is not allowed. A model without reasoning: no `thinkingConfig`. | `S:105-114`, `G:323-325` |
| G11 | Reader: first candidate; `thought: true` is thinking, else text; a call arrives whole. A missing or repeated id becomes `{name}_{ms}_{n}`. The last non-empty signature of a block is kept. | `G:53-164`, `S:130-146` |
| G12 | Stop: `STOP` → stop, or tool use when there are calls; `MAX_TOKENS` and `CONTINUATION` → length; every other reason → error `Provider stopped with: {reason}`. | `G:165-171, 218-223`, `S:497-532` |
| G13 | `promptFeedback.blockReason` without a finish reason: the text of `formatGooglePromptBlockError("Google", …)`. No finish reason at all: `Google stream ended without a finish reason after receiving {n} chunks` (1: `chunk`). | `G:56-58, 212-217`, `S:482-493` |
| G14 | Usage from the **last** `usageMetadata`: input = prompt − cached, output = candidates + thoughts, cache reads, reasoning = thoughts, total. A missing prompt or output count is "not reported". The prompt count includes cache (MOD-11 U5). Here the counts come from this object, because MOD-11 U1 knows no Google fields; source `pi-normalized`. | `G:172-189`, `packages/adapters/src/runtime/pi/usage/pi-usage.ts:397-399, 510-513` |

## Access

As MOD-11.

## Transactions and order

None.

## Build steps

1. `contents.rs`. 2. `thinking.rs` with a table test over the 34 cards. 3. `body.rs`. 4. `reader.rs`. 5. Registry arm.

## Acceptance tests — `model_wire_google.rs`

1. Golden bodies of the conversation of MOD-23 test 1 for `gemini-2.5-flash`, a Gemini 3 pro, a Gemma 4.
2. History of another model with two parallel calls: only the first has the mark of G7; own signatures unchanged.
3. G9 and G10 for each card: level or budget as expected, no card without an answer.
4. Schema with `const` at depth 3 and a property named `const`.
5. Recorded stream: message, usage, next body with the signatures.
6. `SAFETY`, `MALFORMED_FUNCTION_CALL`, a blocked prompt, a stream without an end.
7. Two calls without ids in one answer get different ids.
8. Usage events in three chunks: the last one counts, once.
9. The key is in no address, log line or error text.

## Traps

- `usageMetadata` comes with every chunk and is cumulative. Do not add.
- `thoughtSignature` on a text part does not make it thinking.
- The request field names are in camel case; the API accepts both, the tests compare camel case.

## Open points

- TS does not read the raw events for this protocol, so its usage source is `pi-normalized`. Keep it: reports group by it.
