# TOOL-11 · A run asks its person, waits, and goes on with the answer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2, TOOL-10, T3 (allow list), T5 |
| Grade | C (the same code later commits approvals and secrets). Before the run Ari or Opus writes `crates/db/tests/pg_run_answers.rs` and `bins/api/tests/pg_threads_answer.rs` with the cases below. Deep review after the run. |
| Size | 1 procedure, 1 tool · about 1,250 new lines |
| Files you may create or edit | new: `crates/db/src/run_input.rs`, `crates/db/src/run_input/{ask_block,answer,text_answer}.rs`, `bins/api/src/rpc_thread_answers_pg.rs`, `bins/worker/src/run_tools/ask_user.rs`, `bins/worker/src/run_turn/pause.rs`; edit: `bins/api/src/store_pg.rs` (the one call in the send transaction, T11-15) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_input;` · `bins/api/src/lib.rs`: module line · `bins/api/src/app.rs`: mount · `bins/api/src/pg_procedures.rs`: `threads/answer` · `bins/worker/src/run_tools/mod.rs`: `ask_user` between the area comments · `bins/worker/src/run_turn/mod.rs`: `pub mod pause;` |

## Scope

Putting a running run into `waiting_input` with a card, the tool `ask_user`, the procedure `threads/answer`, answers typed as an ordinary message, and waking the run.

The commit function has one branch per card kind. This package writes the question branch. TOOL-5 adds the approval branch, CON-area the secret branch; both plug in through the traits below. Until they do, an answer to such a card gives the CONFLICT of T11-9.

Not here: questions of a tool's server in the middle of a call (TOOL-37), takeover of the computer (TOOL-18, TOOL-32), approvals (TOOL-5).

## Today in Rust

- T5 `run_settlement`: `lock_run_thread`, `lock_fenced_run`, `Release::WaitingInput { checkpoint }`. Use them for the pause; never write run status by hand.
- TOOL-10 saves the turn before the pause and resumes it. TOOL-2 has `add_message_in`, `replace_block_in`, `append_event_in`, `notify_thread`.
- `bins/api/src/rpc_threads2.rs` has no `threads/answer`. `bins/api/src/store_pg.rs` `send` starts or joins a run and never looks at a waiting card.
- `rakazo_contracts` has the block type `ask`. Check that `answerMessageId`, `dismissed`, `expired`, `remembered` survive a read and write; stored blocks with unknown fields must stay as they are (TOOL-2 gives block editing on stored JSON).

## Contract

```rust
// crates/db/src/run_input.rs
pub struct PauseInput<'a> { pub lease: RunLeaseRef<'a>, pub blocks: Vec<Value>, pub offered_actions: Option<Vec<AskAction>>,
    pub request_thread_id: Option<&'a str> }
pub struct Paused { pub continuation_run_id: Option<String>, pub notify: ThreadNotice }
/// `extra` runs in the same transaction after the run waits: expiry jobs, forgetting secrets.
pub async fn pause_run_in(tx: &mut PgTx<'_>, input: PauseInput<'_>) -> Result<Paused, RunInputError>;

pub struct AnswerInput { pub space_id, pub thread_id, pub run_id, pub message_id, pub answered_by: String,
    pub answer: String, pub client_nonce: Option<String>, pub answer_message_id: Option<String>,
    pub fields: Option<Vec<LoginField>>, pub username: Option<String>, pub remember: Option<bool>,
    pub dismiss: bool, pub expired: bool }
#[async_trait] pub trait CardBranch: Send + Sync {          // approval, secret
    fn handles(&self, ask: &AskBlock) -> bool;
    async fn commit(&self, tx: &mut PgTx<'_>, run: &WaitingRun, ask: &AskBlock, input: &AnswerInput)
        -> Result<BranchOutcome, RunInputError>;            // recorded answer, extra block fields, audit note
}
pub async fn answer_run_input(pool, ring, branches: &[&dyn CardBranch], input) -> Result<Option<Answered>, RunInputError>;
pub async fn answer_with_text_in(tx, input) -> Result<Option<Answered>, RunInputError>;
```

`Ok(None)` is "not awaiting this answer". The async trait is written with boxed futures as in TOOL-1.

## Tables

`runs` (`status`, `checkpoint`, `trigger`, `sourceMessageId`, lease fields, `wakeAt`), `attempts` (`status`, `finishedAt`), `tasks.prompt` (sealed), `messages.blocks` (sealed), `events` (sealed payload), `computer_execution_leases` (this run's rows expire on pause), `rakazo_runs` through T5.

## Behaviour

Paths: `thread-ask.ts` = `packages/db/src/threads/thread-ask.ts`; others below `packages/`.

| Id | Rule | TS |
|---|---|---|
| T11-1 | Pause, one transaction: thread row locked; run must be `running` with owner and fence; run → `waiting_input`, lease cleared, `wakeAt` null; with offered actions `checkpoint` = `{"kind":"choice_ask_v1","actions":[{id,label}]}`; computer execution leases of the run expire; the attempt → `waiting_input` with `finishedAt`; extra jobs; message with the card; event `thread.message.created`; event `run.waiting_input {userId}`; transient events of the run deleted; unread hand-overs released; pending steering messages start a new run. No row changed → nothing is written, `RunLost`. | `thread-ask.ts:882-980, 94-98` |
| T11-2 | After commit: notify the thread, publish the change `runs` of the space, wake the follow-up run, send the push notice of T11-5. | `thread-ask.ts:982-991`; `adapters/src/runs/turn/run-turn-pause.ts:24-75` |
| T11-3 | `ask_user`: description and schema verbatim. The runtime answers it; it never passes the approval decision and never has an effect row. The turn is saved (TOOL-10) before the pause. | `adapters/src/tools/builtin-conversation.tool-definition.ts:148-167`; `run-turn-pause.ts:24-75` |
| T11-4 | `ask_user` is offered only where somebody can answer: take the conditions from the selection rules (helper, channel and unattended runs). A run that may not ask gets the reason text. | `adapters/src/runs/tools/run-tool-selection.ts:198-457` |
| T11-5 | Push notice: kind `help`, title `"{bot} needs an answer"` as in the cited lines, no question text when the source says so. | `run-turn-pause.ts:24-75` |
| T11-6 | Who answers: only the run's own user. The card must be the first unanswered `ask` of a bot message of this run in this thread. A helper's card may stand in the thread of its source message. | `thread-ask.ts:198-207, 250-286` |
| T11-7 | A choice is recognized by id or label as in `resolveAskChoice`; the stored answer is the id, the resume text is `Selected choice {id}: {label}`, with the label taken from the checkpoint. Any other text is a free answer. | `thread-ask.ts:100-120, 289-290, 439, 561-574` |
| T11-8 | Input check: `dismiss` only with an empty answer, no login fields, no nonce; `fields` only with an empty answer; otherwise the answer is not empty: `"Send either an answer or a dismissal"`. `remember` only with login fields: `"Only a website login can be used without saving it"`. | `contracts/src/threads/threads-rpc.ts:34-65, 218-229` |
| T11-9 | Refusals: not awaiting → 409 `"This prompt is no longer awaiting an answer"`. A secret answer that is too long → 400 with the message of `AnswerTooLongError`. `expectedThreadId` that is not the shown thread → refused as `assertShownThread` does. | `apps/api/src/routes/threads.ts:157-219, 748-752` |
| T11-10 | Commit: thread lock; run `waiting_input` → `queued` as the first write (this decides between two answers); a choice clears `checkpoint`. A card from the creation intro (`trigger = created`) or a check-in routine answered by a question becomes `trigger = user`, with the answering message as source when there is one; for `created` the saved intro turn is retired. | `thread-ask.ts:401-437`; `db/src/runs/run-turn-checkpoint.ts` (`retireIntroTurnCheckpoint`) |
| T11-11 | The task prompt becomes the answer in a conversation; in other runs it becomes `{prompt}\n\n{question}\nAnswer: {answer}`. | `thread-ask.ts:127-136, 564-574` |
| T11-12 | An answer spoken in a call (the nonce carries the call id) also adds a user message with the text and its event; never for a secret card. | `thread-ask.ts:439-465` |
| T11-13 | Only the answered block changes: `status: answered`, `answer`, `answerMessageId`, `dismissed`, `expired`, `remembered` when they apply. Event `thread.message.updated`. | `thread-ask.ts:577-615` |
| T11-14 | After commit: audit (branch), notify, change `runs`, wake the run. A failed wake does not fail the call: the sweep finds the queued run. | `thread-ask.ts:650-667`; `apps/api/src/routes/threads.ts:217` |
| T11-15 | A typed message answers a waiting question: text not empty; the run's newest 50 bot messages hold an open text question (not approval, not secret); the message quotes the card, or the card is the latest message when reactions and other members' open questions are passed over. The message is stored first and becomes `answerMessageId`. It then starts no run of its own. | `thread-ask.ts:210-215, 766-880`; `db/src/threads/events.ts:464-709` |
| T11-16 | When a message does not answer the card but starts the person's next turn, an open question is closed and its run is cancelled, with attempt, saved turn, run secrets, task and events. It is never done for a secret or approval card. | `thread-ask.ts:669-764`; `events.ts:464-709` |
| T11-17 | Analytics of the first bot's intro is not ported. | `threads.ts:158-185` |

## Access

`threads/answer` resolves the thread as `threads/send` does (conversation access is in main), then T11-6. Another member, a former member and an outsider get the same CONFLICT or NOT_FOUND as today, and no hint that a card exists.

## Transactions and order

Order: membership → thread → worker copy → run → message. The same order as `clear`, `finalize`, `stop`. Space keys are unwrapped before the transaction. No wake and no notice before commit.

## Build steps

1. `ask_block.rs`: find, classify and edit the stored block. 2. `pause_run_in`. 3. `answer.rs` with the question branch. 4. `ask_user.rs`, `pause.rs`. 5. The handler and its allow-list line. 6. `text_answer.rs` and the call in the send transaction.

## Acceptance tests

`pg_run_answers.rs`
1. Pause: all rows of T11-1; wrong fence: nothing written.
2. Answer a free question: run queued, prompt, block, event; the next attempt resumes the saved turn with the answer as the result of `ask_user`.
3. Choice by id, by label, by other text.
4. Two answers at once: one succeeds, one is refused; one prompt.
5. Answer and stop at once, answer and clear at once, 50 rounds: no deadlock, one outcome.
6. Another member answers: refused, nothing changed.
7. A routine's card: the prompt keeps the instructions and earlier answers.
8. Created intro answered by a message: trigger `user`, source message set, saved turn retired.
9. A block with an unknown field keeps it.
10. A typed message answers; with a newer bot message in between it does not and starts its own run; with only a reaction in between it does.
11. A new message retires an open question, and never an approval or secret card.
`pg_threads_answer.rs`
12. Input checks T11-8, refusals T11-9, outsider, former member, signed out, after restart.
13. A card of a kind without a branch: CONFLICT, nothing changed.

## Traps

- `checkpoint` in `runs` holds the choice list here; the saved turn lives in `external_effects`. Do not mix them.
- The question text goes into the prompt, but never into a log.
- The worker copy must leave `running` in the same transaction, or the sweep starts the run again while it waits.

## Open points

- Rust's public API shows `waiting_input` as "needs input"; an answer through the public API is not part of the TS routes and is not added.
