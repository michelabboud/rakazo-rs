# TOOL-37 · A tool's server asks the person in the middle of a call

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2, TOOL-8 (push sender), T3. Used by CON-7. |
| Before the run (coordinator) | A direct edge to `aws-lc-rs` (already in `Cargo.lock` through `lettre`) in `crates/auth/Cargo.toml`, for X25519. No new crate. |
| Grade | C (sealed values). Ari or Opus writes the vector test and cases 1–8 first. |
| Size | 1 procedure · about 750 new lines |
| Files you may create or edit | new: `crates/auth/src/sealed_box.rs`, `crates/db/src/tool_questions.rs`, `crates/contracts/src/tool_question_values.rs`, `bins/api/src/rpc_tool_questions_pg.rs`, `bins/worker/src/run_tools/tool_question.rs` |
| Shared lines | module lines in the five crates · `bins/api/src/app.rs`: mount · `pg_procedures.rs`: `threads/answerToolQuestion` · worker start of an attempt: one call of `expire_run_tool_questions` |

## Scope

The card `tool_question`, the waiting call in the worker, the answer, sealing the values to the waiting call, and closing cards whose call is gone. Not here: the MCP side that receives the question (CON-3, CON-7).

## Today in Rust

Nothing. `rakazo_contracts` may have the block type; check its fields against `contracts/src/integrations/tool-question.ts:57-63` and the block `tool_question` (`question`, `status`, `expiresAt`, `publicKey`, `sealedValues`).

## Contract

```rust
pub async fn ask_person(ctx: Arc<RunToolContext>, question: ToolQuestion, signal: AbortSignal)
    -> Result<ToolQuestionAnswer, ToolError>;   // Accept{values} | Decline | Cancel
pub fn can_ask(ctx: &RunToolContext) -> bool;   // CON-7 declines the question when false
```

## Behaviour

| Id | Rule | TS (`packages/…`) |
|---|---|---|
| T37-1 | May ask: the owner started the run by a message in the app; not from a channel, not a routine, not a messaging run. | `adapters/src/runs/tools/run-tool-questions.ts:19-34` |
| T37-2 | The wait is 10 minutes and ends with the call's or the run's abort. The run stays `running` and keeps its lease. | `run-tool-questions.ts:17, 86` |
| T37-3 | A new X25519 key pair per question. Only the public half is stored. | `run-tool-questions.ts:51-57`; `core/src/node/sealed-box.ts:42-71` |
| T37-4 | Push notice: kind `help`, `"{bot} needs an answer"`, body = the name of the integration, never the server's text. | `run-tool-questions.ts:59-70` |
| T37-5 | The waiting call remembers the last event number of the thread before it posts the card, then follows the thread. At each change of the card it reads the row. At the end of the wait it reads once more and closes an open card as `expired`. | `run-tool-questions.ts:42-50, 72-108` |
| T37-6 | Answer: thread lock; bot message of this thread with a run; the run's user is the caller; card `pending`, run `running`, not past `expiresAt`. Otherwise 409 `"This question is no longer open"`. | `db/src/threads/tool-questions.ts:86-113` |
| T37-7 | Values are checked against the form: unknown field, missing required field, type, bounds, formats. Message `"{label}: {problem}"`, `"{label} is required"`, `"Unknown field {name}"`, 400. At most 10 fields, text at most 2,000. | `contracts/src/integrations/tool-question.ts:83-145`; `contracts/src/threads/threads-rpc.ts:231-242` |
| T37-8 | Accepted values are sealed to the public key before the row is written. The event never carries `sealedValues`. | `tool-questions.ts:54-77, 115-126` |
| T37-9 | Taking the answer removes `sealedValues` from the row in the same transaction. | `tool-questions.ts:137-159` |
| T37-10 | Values are checked again after opening. Unreadable → `Cancel` and a log line without content. | `run-tool-questions.ts:74-85, 111-121` |
| T37-11 | When an attempt starts, open cards and untaken answers of the run are closed as expired. One damaged card does not stop the others. | `tool-questions.ts:161-194` |
| T37-12 | Sealed form: `ephemeral.iv.body.tag`, base64url without padding; X25519; HKDF-SHA-256 with salt `"{ephemeral}.{recipient}"`, info `rakazo sealed box v1`, 32 bytes; AES-256-GCM, 12-byte iv, full 16-byte tag; exactly four parts. | `sealed-box.ts:12-88` |

## Access

As `threads/send` for the thread, then T37-6. Every reader of a shared chat sees the card, its state and no value.

## Transactions and order

Thread → run (read) → message. Nothing waits inside a transaction: the call holds no database connection while it waits.

## Build steps

1. `sealed_box.rs` with a vector produced by the TS function (the test author supplies it). 2. Value check. 3. Repository. 4. Handler. 5. `ask_person`. 6. Closing at attempt start.

## Acceptance tests — `crates/db/tests/pg_tool_questions.rs`, `bins/api/tests/pg_tool_questions.rs`

1. Accept, decline, time-out, abort. 2. Two answers at once. 3. Another member, former member, outsider. 4. Run ended meanwhile. 5. The row, the event and the log hold no value. 6. A TS-sealed box opens, a changed byte, a short tag, five parts do not. 7. Answer arrives between card and wait. 8. Restart of the worker closes the card. 9. Each problem text of T37-7.

## Traps

- A field may be called `__proto__` or `toString`. Use the map given, no fixed struct.
- Numbers: `1.0` is a whole number.

## Open points

- None.
