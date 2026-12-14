# MOD-12 · Backup models, repeats and recoveries inside a run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-10, MOD-11, MOD-24, MOD-19 (E2), TOOL-3 (`ModelCall`, continuation), TOOL-10 (`on_model_change`), ACC-7 (`ai_consent.rs`) |
| Grade | B (many branches around outside calls; a wrong branch repeats a paid request) |
| Size | 0 procedures · about 1,300 new lines |
| Files you may create or edit | new `crates/adapters/src/models/chain/{mod,attempt,recovery,selector,limits,join}.rs`, `bins/worker/src/run_turn/model_backups.rs`; `crates/adapters/src/models/mod.rs` (module line); edit `crates/adapters/src/pi_runtime.rs` and `crates/adapters/src/pi_loop/` (only the places that build the `ModelCall`, join text and make the final error), `bins/worker/src/dispatch.rs` (pass backups and resolver), `crates/adapters/src/agent_runtime.rs` (request fields below); new `crates/adapters/tests/model_chain.rs`, `bins/worker/tests/pg_model_backups.rs` |
| Shared lines | `bins/worker/src/run_turn/mod.rs`: `pub mod model_backups;` |

**F** = `packages/adapters/src/runtime/pi/pi-runtime-fallback.ts`, **B** = `packages/adapters/src/runtime/pi/pi-runtime-backups.ts`, **G** = `packages/adapters/src/runs/turn/run-model-start.ts`, **U** = `packages/adapters/src/runs/turn/run-model-turn.ts`, **I** = `packages/adapters/src/runtime/pi/pi-runtime.ts`.

## Scope

One model call of the loop becomes: try, repeat, adjust, or move to the next backup, then hand one answer or one error to the loop. And the start of a run on a backup when its own model cannot be opened.

Not here: one HTTP request and its W7 repeats (MOD-11), what an error means (MOD-24), opening a connection (MOD-10), charging and usage rows (BIL-13), an error in a tool (TOOL-3).

## Today in Rust

- No backups, no repeats after a failed call, no continuation of a cut reply. `pi_runtime.rs` ends the turn on the first error. Text is sent on as it arrives; keep that for the first visible text.
- `crates/adapters/src/context.rs`: context budget and image limits. Reuse its functions for "does it fit".
- TOOL-3 T3-18 has the silent continuation after a tool result. Keep it apart from C1 to C4.

## Tables

`runs`: read `modelPinned`; written `modelProvider`, `modelId`. The worker's copy `rakazo_runs` (made by the worker itself, not in the base schema) gets the same two values in the same transaction (its columns: `run_context/pg.rs:412-470`).

## Interface

```rust
pub struct BackupChoice { pub provider: String, pub model: String, pub connection_id: Option<String>, pub level: Option<ThinkingLevel> }
#[async_trait] pub trait BackupSource: Send + Sync {
    async fn open(&self, choice: &BackupChoice) -> Result<AgentRunModel, BackupError>;   // MOD-10, "stored secret required"
    async fn changed(&self, model: &AgentRunModel) -> Result<(), BackupError>;           // N6
}
pub struct ChainedModelCall { .. }      // implements ModelCall; holds the run's state: attempted, outcomes, limits, levels
```

`AgentRunRequest` gets `backups: Vec<BackupChoice>` and the source. Use boxed futures if the workspace has no `async_trait`.

## Behaviour

**Start and choice**

| Id | Rule | TS |
|---|---|---|
| N1 | Start on the first backup that opens. Called by MOD-10 B3 and B4. Not for a pinned run, a scripted run or one with a fixed connection. In the saved order, each opened with "stored secret required"; provider, model, level of the choice (none when not set) become the run's. One that does not open is not offered again in this run. Nothing opens → the first failure stands. One warning `model.primary_unavailable.backup_used` with run id, provider, model; never an error text. | `G:33-91` |
| N2 | The list: the fallbacks of the effective role `main` (MOD-19 E2), without those whose receiving company the member declined (ACC-7). Loaded once. If loading fails: no backups, one warning. Also given to a pinned run, for use during the run. | `G:43-53`; `U:285-320` |
| N3 | Next backup, in the saved order: skip those already tried, the one that is running, and the reasons below. Reasons are stored word for word: "The saved backup connection no longer matches this model." · "No credential is available for the backup model." (not for a compatible server) · "The backup model is unavailable." · "The backup model does not support the requested thinking level." (level set, not `off`, model cannot think) · "The request exceeds the backup model's image limit." · "Conversation exceeds the backup model's context limit." · "The backup model cannot use the images required by this request." · "The backup connection or request could not be prepared." | `B:109-198` |
| N4 | The three reasons about fit count for this call only, all others for the whole run. A backup on which an unread tool result would be shortened is kept for the end: it is taken only when no other fits whole. | `B:30-107, 160-215` |
| N5 | A backup runs at its own level, or the model's default; never at the level of the main model. It gets a fresh time window, fresh repeats and fresh recoveries. | `F:329-341, 371-378` |
| N6 | Before the first request on it: `changed`. The model must be one of the run's, else "Model is not selected" or, when opening, "Backup model is not selected". Update the run `WHERE id, status = 'running', "leaseOwner", "leaseFence"`; no row → "Run lease was lost before the backup model could be used" and the turn ends. Computer steps (MOD-10 B6) do not change the run's model. | `U:296-342` |
| N7 | The switch holds for the rest of the run. Signed thinking in messages written before it is left out from then on; plain reasoning text stays. | `F:106-118, 255-261`; `packages/adapters/src/runtime/thinking-signatures.ts:11-54` |

**One call**

| Id | Rule | TS |
|---|---|---|
| A1 | Visible = non-empty answer text. Thinking and tool calls are held back until the call ends. When an empty answer would be repeated (A8), text of only spaces is held back as well. | `F:120-158, 820-833` |
| A2 | Time for all tries on one model: the header limit of MOD-11 W5 (120 s). A repeat gets what is left. Nothing left → the first repeatable error is the result. Waiting in the pacer does not count. | `F:296-351, 400` |
| A3 | With backups configured, MOD-11 does no repeats of its own (W7 count 0). | `F:416-417` |
| A4 | The request does not fit this model's context or images, known before sending: record it for this model, next backup, else the error. | `F:422-439` |
| A5 | Same model again after 2, 8 and 20 s, only for a passing error (MOD-24 F6), only within A2. After the idle limit of MOD-11: one repeat after 2 s with a new window. | `F:62, 614-640` |
| A6 | Error before visible text, not cancelled: the first rule of the next table that applies. Error after visible text: C1, else the error with the text so far. | `F:440-682` |
| A7 | Cancelled: nothing more is sent, waiting ends at once, the result is "Model request was aborted" and is not a failure of the model. | `F:299-303` |
| A8 | Empty answer (no text, no call, no length stop): repeat after 2 s and after 8 s, then the next backup, then the empty answer is passed on. Only when the loop says that an empty answer is not allowed here. | `F:64, 777-813` |
| A9 | A good answer clears the stored first failure and the outcome of this model. | `F:684-687` |
| A10 | Failure after everything: with at least one outcome and an outcome for every backup, the error is the fallback text of MOD-24 J5 (first failure, then the outcomes in the order they happened). Else the last error, sanitised, with the line of MOD-11 W16. Class by MOD-24 K. | `I:1397-1427` |

**Errors before visible text, in this order**

| Id | Error | Reaction | TS |
|---|---|---|---|
| R1 | Malformed tool call (MOD-24 J4) | the same request once per call, counts as a recovery (C5) | `F:463-485` |
| R2 | A compatible server names a smaller window ("maximum context length is N tokens", "model's context length (N", `"n_ctx": N`, "loaded with context length of only N tokens"; text up to 16,384 characters), or `groq` answers 413 with code `rate_limit_exceeded`, type `tokens` and "on tokens per minute (TPM): Limit N, Requested M," with M > N | window = ⌊0.85·N⌋ when smaller than now; the context is built again; same model once. Too small for instructions and output → `MODEL_CONTEXT_TOO_SMALL_ERROR`, for `groq` `MODEL_REQUEST_LIMIT_ERROR`, and the next backup | `F:486-534`; `packages/adapters/src/runtime/context/reported-context-window.ts:4-32`; `packages/adapters/src/models/endpoints/request-window.ts:1-5`; `packages/adapters/src/providers/model/groq/request-budget.ts` |
| R3 | `openrouter`, 402, `limit_source` = `openrouter_credits`, text "This request requires more credits, or fewer max_tokens. You requested up to N tokens, but can only afford M." with 1 ≤ M < N and M below the present limit | output limit M for this connection in this run, same model | `F:535-554`; `packages/adapters/src/models/endpoints/openrouter-output-budget.ts:2-38` |
| R4 | The error lists the accepted reasoning efforts, or refuses an effort while `off` is sent as a value | level map narrowed for this connection, once | `F:556-571`; `packages/adapters/src/runtime/pi/pi-runtime-models.ts:272-321` |
| R5 | A signed thinking part is refused ("invalid signature in thinking block", "bound to a different conversation", "invalid_encrypted_content") | signed and redacted thinking is left out for the rest of the run, same model | `F:572-586`; `thinking-signatures.ts:11-54` |
| R6 | Request too large (MOD-24 J2), endpoint paused (J3), provider unavailable (F5) or credential refused (F3) | next backup; none left and passing → A5 | `F:587-640` |
| R7 | anything else | the error | `F:674-682` |

**Cut answers**

| Id | Rule | TS |
|---|---|---|
| C1 | A passing error after visible text, without a tool call, not already in a continuation, recoveries left: the text so far stays as an answer, and the loop sends one automated user message `CUT_REPLY_CONTINUATION_PROMPT`. | `F:642-673`; `packages/adapters/src/runs/assembly/continuation.prompt.ts:8-11` |
| C2 | Output limit reached in text: the same with `cutReplyAtLimitPrompt(cut)` and more room (C6). | `F:718-757`; same file `:12-30` |
| C3 | Output limit reached inside a tool call: the calls are removed, the next call gets more room. | `F:688-717` |
| C4 | Output limit without text or call: once again with more room; then the next backup or the error. | `F:758-776` |
| C5 | Recoveries R1, C1, C2, C3 together at most 3 per run. After that: `MODEL_OUTPUT_CUT_ERROR` when there is text (it stays visible), else `MODEL_OUTPUT_LIMIT_ERROR`. | `F:160, 688-757` |
| C6 | More room: when the member set no output limit, twice the last one, at most the card's limit, the limit of R3 and the reserve of `context.rs` (a quarter of the window); if that is not more, or a limit was set: the next lower thinking level the model has, never `off`; none → no repeat. | `F:203-242` |
| C7 | Joining: the start of the continuation that repeats the end of the cut text is removed. Longest match of 4 to 240 characters; an ellipsis `…` or `...` with following spaces before such a match goes too. After C2 the cut text loses its trailing spaces first, and a last word shorter than 4 characters may match whole. Hold back at most 244 characters of the new text until decided. No new message, no separator. | `F:161-202`; `I:925-945, 955-975` |

## Access

Backups are opened with the run's member and space only, through MOD-10. Never the server's key, never the key of the model before.

## Transactions and order

N6 is one short transaction, finished before the request. No transaction is open during a call or a wait. Every request goes through BIL-13's observer with its own `callId` and the provider, model and connection that served it; one event `Usage` per request, also for those that were thrown away.

## Build steps

1. `limits.rs` (R2 to R4, C6) and `join.rs` (C7): pure, with the TS tests beside the sources. 2. `selector.rs` (N3, N4) with a fake source. 3. `attempt.rs`, `recovery.rs`: the loop of A and R with a scripted `ModelCall` and a paused clock. 4. Put `ChainedModelCall` around `ProtocolModelCall` (inside it the metered call, so each try is charged). 5. `model_backups.rs`: N1, N2, N6. 6. Final error A10.

## Acceptance tests

`crates/adapters/tests/model_chain.rs`; start from the cases of `pi-runtime-fallback.test.ts`, `pi-runtime-model-recovery.test.ts` and `pi-runtime-error.test.ts` in `packages/adapters/src/runtime/pi/`.

1. 503 twice, then an answer, no backup: waits 2 and 8 s, one answer, three usage events.
2. 503 with a backup: no wait, one request to each, `changed` before the second.
3. 401 with and without a backup: second model; error at once.
4. 400 "invalid input": no repeat, no backup.
5. Three backups: one without secret, one too small, one good: outcomes and order; all bad → the JSON text of A10, exact.
6. Two backups, the first would shorten an unread result: the second is taken; without it the first.
7. Each of R1 to R5 once, then its second occurrence in the same run.
8. Connection lost after "Hello wor": continuation "world" → "Hello world"; continuation "… Hello world" → no repeat. Table for C7 with emoji at the cut.
9. Four cut answers: the fourth gives the error of C5, the text stays.
10. Thinking for 60 s, then an error: nothing was shown, the call is repeated.
11. Cancel during a wait, during the opening of a backup and during `changed`: no request after it.
12. After a switch the next request has no signed thinking of the first model, and the level of the backup.
13. Time window: 100 s used by the first try, the repeat has a header limit of at most 20 s.

`bins/worker/tests/pg_model_backups.rs`: 14. Main connection deleted: the run answers with the backup, both run rows name it. 15. Pinned run: fails instead. 16. Lease taken by another worker before the switch: no request to the backup, no row changed. 17. Declined company: not used. 18. The backup's secret row is missing while the server has a key for that provider: skipped, the server's key is not used. 19. A retry of that run (a new run) starts with the main model again.

## Traps

- "Visible" decides everything. A tool call that already arrived is not visible and not executed; it is thrown away with the try.
- A repeat after visible text would show the text twice. Only C1 and C2 may go on then.
- The wait must watch the cancel signal and the stop signal of the worker.
- Slicing for C7 is by characters of the stored text (UTF-16 units in TS): never cut inside an emoji.
- Outcomes keep their insertion order; a `HashMap` would change the JSON text.
- A skipped backup of one call may fit the next call, when the context became shorter.

## Open points

- Usage rows of a member's own key are written by BIL-13 (its A1, A3). Until it is merged, the `Usage` events are only counted, as today; do not write rows here.
