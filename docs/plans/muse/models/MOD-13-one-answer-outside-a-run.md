# MOD-13 · One answer of a bot's model outside a run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-1 (`models/ask.rs`: the types), MOD-8 (the crate `crates/model-access`, `ModelAccess`), MOD-10 (`for_background`), MOD-11, MOD-24 (class of an error), BIL-3 (`record_usage`) |
| Used by | MTG-6, MTG-13, MTG-18, PAG-8. They can be built before this package with a fake of `AskModel` |
| Grade | **C** one person's text goes out with a saved key, or is paid by the server. Tests by Ari or Opus before the run |
| Size | 0 procedures · about 450 new lines |
| Files you may create or edit | new `crates/model-access/src/ask.rs`; new `bins/api/src/model_ask.rs`, `bins/worker/src/model_ask.rs` (building only); new `crates/model-access/tests/pg_ask_model.rs` |
| Shared lines | `crates/model-access/src/lib.rs`: `pub mod ask;` · `bins/api/src/lib.rs` and `bins/worker/src/lib.rs`: `pub mod model_ask;` · `bins/api/src/app.rs` and `bins/worker/src/main.rs`: one field `Arc<dyn AskModel>` in the state |

## Scope

The real `AskModel`: choose and open the model of a bot for one person, send one request without history and tools, return the text, store the usage.

Not here: prompts, how an answer is read, time limits, consent, whether the person may use the server's credits: each caller does this. The judge of team chats (MSG-15) and the automatic review (TOOL-7) choose another model; they use `MOD-10`'s `connection::open` and then `ask`. The key of a linked connection for voice is `linked_model_key` in MOD-8.

## Today in Rust

`crates/adapters/src/models/ask.rs` (MOD-1) has `AskScope`, `BotModel`, `Ask`, `AskError`, `AskModel`. `AgentRuntime::run` in `crates/adapters/src/agent_runtime.rs` streams events. Nothing connects them; the API has no model runtime on PostgreSQL.

## Tables

Read: through MOD-10. Written: `usage_records` through `record_usage`; `callId` is unique, a trigger counts `auditRevision` and another one writes the audit entry: no code for either.

## Behaviour

`T` = `packages/adapters/src/runs/turn/run-model.ts`, `A` = `apps/api/src/meetings/meeting-answers.ts`, `V` = `packages/adapters/src/pages/page-revision.ts`, `H` = `apps/api/src/calls/speech-summary.ts`.

**`bot_model`**

| Id | Rule | TS |
|---|---|---|
| B1 | The runtime is the scripted one → `NoModel`, nothing is read. `scripted()` says so; callers with a fixed offline answer ask it first. | `A:44, 157-170` |
| B2 | MOD-10 `for_background(user, space, bot)`. Its text `Connect a model in Settings before running bots.` → `NoModel`. Provider `scripted` → `NoModel`. | `A:161-169`, `H:60-64` |
| B3 | Other final errors (model not allowed, connection must be renewed, secret missing) → `Refused` with their text. Secret store, database, no connection, 5xx while refreshing → `Temporary`. | `T:812-836` |
| B4 | `context_window` and `max_output`: the saved limit, else the card of MOD-1 for this provider and id, else `None`. | `A:50-60` |
| B5 | The same scope opened twice reads twice. Keep nothing between calls: a removed connection must not answer again. | — |

**`ask`**

| Id | Rule | TS |
|---|---|---|
| C1 | One `AgentRunRequest`: `run_id` = `thread_id` = `operation_id`, the scope's bot, history empty, tools empty, silent empty answer allowed, no backups, `usage_operation_kind` = `kind`. Context: the same operation id as trace id, user, space, bot, signal. | `A:125-140`, `V:290-310`, `H:66-90` |
| C2 | `max_output`: set → the model's limit is replaced by the smaller of both. `thinking_off` → level `off`; else the level of the opened model. | `A:130`, `H:77` |
| C3 | Cancelled before the call → `Cancelled`, nothing is sent. The signal ends a running request; then `Cancelled`, also when text had arrived. | `A:116, 143`, `V:289, 314` |
| C4 | Answer = the text of the event `Done`; without one, or without text: the empty string. Not trimmed. Text events are not collected. | `A:142-147`, `V:312` |
| C5 | A text that starts (after trimming, any case) with `I hit a problem:` or `Unknown model ` is a failure of the runtime: `Temporary`. | `H:92`, `packages/adapters/src/approvals/auto-review.ts:473-474` |
| C6 | An error of the stream → by MOD-24: account errors and refused sign-ins `Refused` with the text of MOD-24 for people; everything else `Temporary` with the sanitised text. `BotModel::secret_values` are hidden in both. | — |
| C7 | Every `Usage` event that is not marked `accounted`: `record_usage` with the event, user, space, bot, the operation id and the kind. It also happens when the call fails or is cancelled after a request was sent. | `A:118-124, 141`, `V:291-293, 311` |
| C8 | If storing the usage fails: the answer is not returned, `Temporary`. | `A:141` |
| C9 | A model that the server pays for (billing `credits`) needs a charge observer. `trait HostedCharge { fn observer<'a>(&'a self, scope: &'a AskScope) -> BoxFuture<'a, Result<Arc<dyn ModelCallObserver>, AskError>>; }` is given when the service is built, and `bot_model` puts its result in `model.call_observer`. Without one such a model is `Refused`: `Model credit account is unavailable`. A paid call is never made without a hold. | `T:173-185` |

## Access

`user_id` decides whose connection is used, never the bot's owner. The bot is read by id **and** space; a bot of another space → `NoModel`. The caller has checked before that this person may use this bot or page. For PAG-8 the caller passes the page owner.

## Transactions and order

No transaction is open during the request. Order in `ask`: cancelled? → request → usage stored → return.

## Build steps

1. `ask.rs`: `pub struct BotModelAsker { access: ModelAccess, runtime: Arc<dyn AgentRuntime>, charge: Option<Arc<dyn HostedCharge>> }` implementing `AskModel`. 2. `model_ask.rs` in both programs: build it from the existing configuration; the scripted runtime in tests and offline servers. 3. `HostedCharge`: BIL-13's observer. If BIL-13 is merged and its `metered_model.rs` is still in `bins/worker`, pass `None` in the API and report it.

## Acceptance tests — `crates/model-access/tests/pg_ask_model.rs`, with a local model server

1. Bot with its own model; bot without; Space lock; another member asks the same bot: the request carries that member's key.
2. The request has no tools and no history, the two texts unchanged, the output limit of C2 in three cases, thinking off.
3. One usage row per call with operation id, kind, user, space and bot; also after a 500 with usage, also after a cancel during the stream. Refused connection: no row.
4. Nothing configured, scripted runtime, bot of another space → `NoModel`, no request.
5. Sign-in that must be renewed → `Refused`, no request. Store down → `Temporary`.
6. 401 → `Refused`; 503 after the repeats → `Temporary`; a key echoed in the error is in neither text nor log.
7. Empty answer → empty string. `I hit a problem: …` → `Temporary`.
8. Twelve calls at once on one `BotModel`: twelve answers, twelve rows.
9. Billing `credits` without `HostedCharge` → `Refused`, no request; with a fake observer: before, after, then the row, in this order.
10. The connection is removed between two `bot_model` calls: the second does not use it.

## Traps

- `BotModel` holds a key: no `Debug`, never in a job payload, never in a cache.
- The runtime yields an error as the last item of the stream, not as a return value.
- `accounted` events are stored already; a second row would count the call twice.

## Open points

- An agent program as the bot's model (MOD-25) works through the same runtime; its rule K2 gives such a call its own session.
