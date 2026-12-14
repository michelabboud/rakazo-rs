# MOD-24 · Reading what a model provider's error means

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing. MOD-11, MOD-12, MOD-6 and the routines area use it |
| Before the run (coordinator) | 1. Add `regex` as a direct dependency of `crates/adapters` and commit the lock change. It is in `Cargo.lock` already through other crates; use that version, default features. About 35 expressions of TS are moved here, and writing them by hand would be the larger risk. Decided: `runs.error` keeps the provider's cleaned text, as in TS (S1). |
| Grade | B (decides between repeat, backup and stop; its texts are what people read) |
| Size | 0 procedures · about 1,150 new lines |
| Files you may create or edit | new `crates/adapters/src/models/errors/{mod,facts,rejection,normalize,sanitize,class}.rs`; `crates/adapters/src/models/mod.rs` (module line); edit `crates/adapters/src/pi_runtime.rs` (`classify_failure` and `sanitize_provider_text` become calls into it), `bins/worker/src/run_failure.rs` (S1 to S3); new `crates/adapters/tests/model_errors.rs` |
| Shared lines | none |

**E** = `packages/adapter-kit/src/model-errors.ts`, **R** = `packages/core/src/runs/run-error.ts`, **P** = `packages/adapters/src/runtime/pi/pi-runtime-errors.ts`, **C** = `packages/contracts/src/runs/runs.ts`.

## Scope

Pure functions: is the failure passing, does another model help, whose fault is it, what is shown, and which text may be stored. No request, no database.

Not here: acting on the answer (MOD-12), the sign-in of a subscription (MOD-8), texts of computer failures (administrator area; their constants are only looked up).

## Today in Rust

- `pi_runtime.rs`: `PiRunErrorKind` (269) with the nine kinds, right, keep it. `classify_failure` (379) knows about 20 words and no order of TS; replace its body. `sanitize_provider_text` (435) covers `sk-` and `Bearer` only; extend it.
- `bins/worker/src/run_failure.rs` `runtime_failure_message` (44) stores fixed English texts of its own. The apps read the stored text with `normalizeRunError` to choose the summary and the button, so these texts lose the button.
- `rakazo_contracts` has `RUN_ERROR_KINDS`. MOD-1 asks for the edge from `crates/adapters` to it; without it keep the enum.

## Tables

None.

## Behaviour

**How to move the expressions.** Copy each one from the cited line, do not rewrite it. Build them once (`LazyLock`). JS `\b`, `\w`, `\d` are ASCII: write `(?-u:\b)`, `[0-9A-Za-z_]`, `[0-9]`. Flag `i` → `(?i)`, `m` → `(?m)`. `regex` has no look-ahead and no look-behind. These places need a second step in code, each with its own test: `sk-` not after a letter or digit (P:94), `auth: ` not before `Bearer` (P:102), `x-ratelimit-reset` and `retry-after` digits followed by nothing more (C:84-85), `(?<![a-z])current[_ ]quota` (R:527, 549), `MODEL_UNAVAILABLE` (R:300: take the text from `model` up to the first `. ` or 80 characters, then look for the second half; and the `unsupported model` branch not followed by `parameter`, `field`, `option`, `setting`), `SERVER_FILE_PATH` (R:116).

| Id | Rule | Source |
|---|---|---|
| F1 | Facts of an error: all texts in lower case joined with a space, and all status numbers: fields `status`, `statusCode`, `httpStatus`, and numbers 400 to 599 in the text after `http`, `http status`, `status code`, `error code`, `api error (`, or at the start. Input in Rust: the `WireError` of MOD-11 (`text`, `status`) and any string. | E:33-66 |
| F2 | `is_account_exhausted`: a status 400, 402 or 403, no 401, a word of EXHAUSTION_SIGNAL and none of NOT_EXHAUSTION. | E:68-91 |
| F3 | `is_credential_rejected`: 401, or the key and grant words. `MODEL_SIGN_IN_EXPIRED_ERROR` must match. | E:97-103; R:43-45 |
| F4 | `is_sign_in_retry_request`: `"error":"request_failed"` in the text. Used by MOD-8. | E:106-112 |
| F5 | `is_provider_unavailable` (another model may serve the call). Take the checks in exactly the order of the source; each `return` is one test. The order matters: 401, exhausted, file download timed out, 400, ChatGPT usage window, OpenAI credits, other refusals, invalid header value, size and key words, 402, 408/429/5xx, other 4xx, the list of words. | E:115-179 |
| F6 | `is_passing` (the same model may serve it in some seconds): F5 and no 402, not F2, no reset more than one hour away (F7), no long-window limit, and billing words only when a per-minute window is named. | E:186-207 |
| F7 | `quota_reset_at(text, now)`: `x-ratelimit-reset` with 10 to 13 digits (10 = seconds, more = milliseconds), else `retry-after` in seconds; only when more than 60 minutes ahead and below 8.64·10^15. | C:72-99 |
| J1 | `read_provider_error`: prefix `429: …`, `429 …` or `{label} API error (429): …`; then the JSON body; payload = its `error` object when not empty, else the body; a message that is itself a JSON text with an `error` object replaces the payload. Status = the first whole number 100 to 599 of: prefix, `status`, `code` of the body, `error.status`, payload `status`, `code`, `httpCode`; numbers as text count. Text starting with `AccessDeniedException` → 403. | R:772-803 |
| J2 | `request_limit`: 413 → request. Any other status than 400, 422 or none → nothing. A `param` `max_tokens`, `max_completion_tokens` or `max_output_tokens` in payload, `metadata.raw` or its `error` → output. A size code → context. A malformed tool call, a rate or quota word → nothing. Then the size words → context; without a status only a message that starts with "prompt is too long". | R:739-770, 303-325 |
| J3 | `is_paused_endpoint`: 409 and `endpoint is paused`. | R:336-338 |
| J4 | `is_malformed_tool_call`: the text without its prefix, or the message in its JSON, starts with one of the five wordings. | R:265-281 |
| J5 | Fallback text: `{"modelFallbackVersion":1,"primaryError":…,"backups":[{"provider","modelId","status","reason"}]}`, keys in this order. Reading: version 1, text, at least one backup, every field a string, status `failed` or `skipped`; else it is an ordinary text. | R:211-249 |
| N1 | `normalize(text, now)` → `{summary, details, recovery?, retry_may_help?, reset_at?, kind?, period?, status?, provider_message?}`. Take the branches in the order of the source, the summaries word for word, only in English. `recovery`: `connection`, `model` or `plan`. | R:348-720 |
| N2 | Fallback text: summary of the primary error inside "{summary} Backup models failed or were unavailable for this request.", "{summary} Your backup models also failed." or "{summary} No backup model was usable for this request."; details = the primary error, then one line `{provider} {model}: {reason}` per backup; no `provider_message`. | R:385-409 |
| N3 | Fixed texts of the app (the sets at the cited lines, the computer texts and the texts of stuck work included) give themselves as summary; those of a missing model or credits get `recovery: connection`. | R:141-177, 410-457 |
| N4 | Date in "{summary} Resets {date}.": month short and day, UTC, en-US: `Dec 14`. | R:588-616 |
| N5 | `retry_may_help` only for the garbled kinds (MODEL_GARBLED_OUTPUT, J4), never for `data_inspection_failed` or a text cut off by its token limit. | R:283-291, 470-505 |
| X1 | `sanitize_sensitive_text`, after the known secrets of the run: OpenRouter and `sk-` keys, `Bearer …`, signed tokens, `COMPOSIO_API_KEY=…`, values after `api_key`, `access_token`, `password`, `secret`, `auth`, `authorization` with `=` or `:`. Replacement `[redacted]`. Signed tokens: scan the dotted segments once, as the source does. | P:69-103 |
| X1b | **Stricter than TS**, after the expressions of X1, in this order. (1) A web address with a user part, `scheme://user:password@host` or `scheme://user@host`: the user part becomes `[redacted]`, the rest stays. (2) In a web address the value of each query field named `key`, `token`, `sig`, `signature`, `code`, or ending in `_key`, `-key`, `_token`, `-token`, any case → `[redacted]`. (3) A longest run of at least 30 characters of `A-Z a-z 0-9 _ + = -` that has a letter and a digit → `[redacted]`, also inside an address path. Not replaced: a run without capital letters whose parts between `-` and `_` have at most 12 characters each (model ids, UUIDs). | – |
| X2 | A fallback text is cleaned field by field and stays valid JSON; `provider` and `modelId` stay as they are. | P:105-119 |
| X3 | Providers `opencode` and `opencode-go`: a text about the chat session, or "model is unavailable", becomes "OpenCode rejected this chat session. Send the message again." | P:121-129, 208-214 |
| X4 | `provider_failure_text(message)` of a saved assistant message: cancelled → none; `error` → its text, else "The model failed after writing a response." or "The model failed before writing a response."; `length` without text → `MODEL_OUTPUT_LIMIT_ERROR`. | P:39-66 |
| K1 | `failure_class(error, text, provider, primary, accepted)` → `Passing`, `Output`, `Account` or `Server`: kind output → Output; F6 or the text of X3 → Passing; a retired sign-in (marker of MOD-8), or any kind or recovery → Account; 400 or 422 from a compatible or local server → Account; such a server failed after a 2xx answer, without a status → Passing; else Server. | P:165-196 |
| K2 | For a fallback text: the class of the primary error and of every backup that **failed**; the highest in the order Passing, Output, Account, Server counts. | P:143-163 |
| S1 | `user_run_error(text)`: a database error (the TS words, and in Rust every `sqlx::Error`) → "Internal server error"; lines that are stack frames are dropped, server file paths become `[path]`; empty → "Internal server error". The result after X1 is what `runs.error`, the event and the notice get. | R:106-139 |
| S2 | `runtime_failure_message` returns S1 instead of its own sentences. Rows written earlier keep their text; `PiRunErrorKind::user_message` stays only for tests that still use it. | — |
| S3 | The log of a failed run: class, kind, status; the text only on a warning for the classes Passing, Output and Account, after X1; for Server only class and kind. | `packages/adapters/src/runs/lifecycle/run-fail.ts:174-215` |

## Access and transactions

None. No function here logs.

## Build steps

1. `facts.rs` (F) with the 568 lines of `packages/adapter-kit/src/model-errors.test.ts` as a table. 2. `rejection.rs` (J). 3. `normalize.rs` (N) with `packages/core/src/runs/run-error.test.ts` (1,170 lines) as a table; keep its texts in a JSON file under `crates/adapters/tests/fixtures/model_errors/`, secrets in it are invented. 4. `sanitize.rs`, `class.rs`. 5. Replace the two functions in `pi_runtime.rs` and the mapping in `run_failure.rs`.

## Acceptance tests — `crates/adapters/tests/model_errors.rs`

1. Every case of the two TS test files gives the same answer. Cases that need a translator or a `cause` chain of JS objects are left out; list them in the report.
2. One case per branch of F5 and F6, with a text that also matches a later branch, so that the order is proven.
3. J1: the three prefixes, a status as text, an envelope in an envelope, broken JSON, JSON nested 10,000 deep (no crash).
4. J5: written and read again; a backup without `reason` is ordinary text.
5. X1: each kind of key in the middle of a sentence, twice in one text, next to umlauts and emoji; a text of 1 MB of `eyJ` ends in under a second.
6. K2 with: passing + account → account; skipped server failure + passing → passing.
7. S1: a stack trace, a web address with a path (stays), a server path (goes).
7a. X1b as a table: an address with user and password, with a user only, with `?key=…&alt=sse` (`alt` stays), with a 35-character token in the path after a colon; a run of 29 and of 30 characters; a UUID, `deepseek-r1-distill-llama-70b-instruct` and an address without credentials stay. Use made-up values.
7b. For every text of the TS test files: `normalize` gives the same `summary`, `recovery`, `kind` and `status` before and after X1 and X1b.
7c. Worker, PostgreSQL: the provider answers 400 with a text that repeats the saved key, an address with credentials and a long token. `runs.error`, the stored event, the notice and the log have none of the three; the other words of the provider are in `runs.error`.
8. Worker: a run that fails with 401 stores a text whose `normalize` has `recovery: connection`.

## Traps

- `serde_json` refuses JSON deeper than 128 levels. Then the body counts as plain text, as in TS.
- `.` in JS does not match line ends, `[\s\S]` does. Keep the difference.
- A 401 is never "exhausted", also when it says "quota".
- `status` may be 0 or 200 in a body. Only 100 to 599 count, and the first one wins.
- X1 and X1b run before the text is cut, never after: half a key is not recognised.

## Open points

- The label `errorKind` of the event `run.finished` (`packages/db/src/threads/events.ts:1129`) needs `kind`. `crates/db` does not know `crates/adapters`; the worker passes it in.
