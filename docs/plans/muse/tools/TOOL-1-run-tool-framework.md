# TOOL-1 · How a bot's run gets its tools, and how any area adds one

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (`rakazo_db::run_settlement` in main) and T6 (`rakazo_db::tenant` in main). Every package that adds a bot tool depends on this one. |
| Grade | C (approvals are decided on top of this; a mistake repeats an outside action). Before the run Ari or Opus writes `bins/worker/tests/pg_run_tools.rs` with cases 1–22 below. Deep review after the run. |
| Size | about 1,450 new lines without tests |
| Files you may create or edit | new: `crates/core/src/secret_values.rs`, `crates/db/src/external_effects.rs`, `crates/db/src/audit_events.rs`, `bins/worker/src/run_tools/{mod,context,registry,execute,occurrence,reply,schema,probe}.rs`; edit: `bins/worker/src/dispatch.rs`, `bins/worker/src/run_context/{mod,pg}.rs`, `bins/worker/src/run_context/scope.sql` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod secret_values;` · `crates/db/src/lib.rs`: `pub mod audit_events;` and `pub mod external_effects;` · `bins/worker/src/lib.rs`: `pub mod run_tools;` |

## Scope

The per-run tool registry, the context each tool receives, the one path every tool call takes (refuse, check arguments, decide, record the effect, run, store the result, audit), the effect rows on `external_effects`, the audit row, and redaction of known secret values.

Not here: approval cards (TOOL-5) and saved rules (ACC-5), the model loop, checkpoints and `find_tool` (TOOL-3, TOOL-4), posting messages from a tool (TOOL-2), and every real tool. Until TOOL-5 is in main, a call that would need a person's answer is refused (T1-19).

## Today in Rust

- `bins/worker/src/dispatch.rs` `build_run_tools()` returns an empty `ToolsExecutor` once per process; `run_continue_handler_with_tools`, `receipts_for_run`, `PgEffectReceipts` and `handle_run_continue` wire it. Handlers there receive only a `Value`, so no tool can know its run.
- Reuse from `crates/adapters/src/tools_executor.rs` without changing it: `stable_json_value`, `approval_effect_key`, `humanize_tool_name`, `tool_result_error`, `tool_result_fingerprint`, `advance_tool_call_loop_guard`, `advance_over_limit_action_calls`, `loop_guard_stop_text`, `over_limit_stop_text`.
- Reuse from `crates/core/src/approvals.rs`: `tool_requires_approval`, `tool_requires_explicit_approval`, `outside_run_tool_requires_approval`, `tool_result_taints_run`.
- `rakazo_db::effect_receipts` (`public.tool_effect_receipts`) is a Rust-only table. The PostgreSQL path stops using it here; memory mode keeps it. Do not drop the table.
- `bins/worker/src/run_context/pg.rs` already reads the scope this context needs (`Scope`, `Turn`).
- `crates/adapters/src/agent_runtime.rs`: `AgentRunRequest.{tools, unavailable_tool_reasons, execute_tool, secrets}`, `AgentToolExecutionResult`.

## Tables

- `external_effects`: `id` text, `spaceId`, `runId` (both cascade), `kind` text, `idempotencyKey` text unique, `status` text, `request` jsonb not null, `batchActions` jsonb null, `result` jsonb null, `reviewDecision`, `reviewReason`, `reviewModel` text null, `createdAt`, `updatedAt`. Not sealed. Rows with `kind = 'runtime_checkpoint'` belong to the saved turn (TOOL-3): never read, list or write them here.
- `audit_events`: `organizationId` not null, `spaceId`, `spaceName`, `actorType`, `actorId`, `actorLabel`, `action`, `targetType`, `targetId`, `targetLabel`, `outcome`, `runId`, `threadId`, `ip`, `userAgent`, `metadata` jsonb default `{}`, `createdAt`. Insert only; updates are rejected by the database.
- `runs`: `leaseOwner`, `leaseFence` (integer), `status`. `attempts`: the row of this run with `fence = runs."leaseFence"` and `status = 'running'`.

## The contract other areas use

```rust
// bins/worker/src/run_tools/registry.rs
pub struct ToolSpec {
    pub name: Cow<'static, str>,
    pub description: String,
    pub input_schema: Value,          // JSON Schema object, as the model receives it
    pub access: ToolAccess,           // ReadOnly: no effect row. Effect: one effect row per call
    pub order: ToolOrder,             // Parallel | Sequential (never overlaps another call of the response)
    pub listing: ToolListing,         // Listed | Deferred (TOOL-4 moves Deferred behind find_tool)
    pub route: Option<Value>,         // connectors only; ConnectorTool.route JSON
    pub offer: OfferFn,               // fn(&RunToolContext) -> Offer
    pub prepare: Option<PrepareFn>,   // checks and rewrites the call before it is decided
    pub recover: Option<RecoverFn>,   // a call found `executing`: Some(result) settles it, None means uncertain
    pub handler: ToolHandler,
}
pub enum Offer { Offered, Hidden, Unavailable(String) } // the text is what the model reads
pub type OfferFn = Arc<dyn Fn(&RunToolContext) -> Offer + Send + Sync>;
pub type ToolHandler = Arc<dyn Fn(Arc<RunToolContext>, ToolCall)
    -> BoxFuture<'static, Result<ToolReply, ToolError>> + Send + Sync>;
pub type PrepareFn = Arc<dyn Fn(Arc<RunToolContext>, PreparedCall)
    -> BoxFuture<'static, Result<PreparedCall, ToolError>> + Send + Sync>;

pub type RecoverFn = Arc<dyn Fn(Arc<RunToolContext>, ToolCall)
    -> BoxFuture<'static, Result<Option<ToolReply>, ToolError>> + Send + Sync>;

/// Tools only known per run (connected services). Loaded once when the turn starts.
pub trait RunToolSource: Send + Sync {
    fn load(&self, ctx: Arc<RunToolContext>) -> BoxFuture<'static, Result<Vec<ToolSpec>, ToolError>>;
}
impl ToolRegistrar {
    pub fn tool(&mut self, spec: ToolSpec);
    pub fn source(&mut self, source: Arc<dyn RunToolSource>);
}
/// Long-lived things an area builds its own clients from, once, in `register`.
pub struct ToolDeps { pub pool: PgPool, pub ring: Option<Arc<ContentKeyRing>>, pub queue: PgJobQueue, pub env: EnvFn }

// bins/worker/src/run_tools/<area>.rs — the only thing an area adds, plus ONE line in mod.rs
pub fn register(registrar: &mut ToolRegistrar, deps: &ToolDeps);
```

```rust
// bins/worker/src/run_tools/context.rs
pub struct RunToolContext {
    pub deps: ToolDeps,
    pub run: RunScope,          // run_id, task_id, attempt_id, space_id, organization_id, bot_id, bot_name,
                                // bot_owner_id, user_id, thread_id, group_id, private_member_id, trigger,
                                // routine_id, source_message_id, client_nonce, timezone
    pub source: RunSource,      // owner_started, outside, group, private_chat, background_helper
    pub lease: RunLease,        // owner: String, fence: i32 (runs), copy_fence: i64 (rakazo_runs)
    pub signal: AbortSignal,
    pub secrets: RunSecrets,    // add(values), list(), redact(text)
    pub state: RunToolState,    // tainted, tainted_beyond_own_computer, handed_off, occurrence counts, consumed effects,
                                // search_result_urls: BTreeSet<String> (filled by web_search, read by TOOL-5)
    pub offered: BTreeSet<String>,
    pub areas: AreaState,       // one value per type, for what an area keeps during this attempt:
                                // get_or_init<T: Default + Send + Sync + 'static>() -> Arc<T>. Never stored.
}
impl RunToolContext {
    /// Space and membership locked, then this run's row FOR SHARE with the lease checked.
    pub async fn begin_write(&self) -> Result<Transaction<'_, Postgres>, ToolError>;
    /// The same, but the named thread row is locked FOR UPDATE before the run row.
    pub async fn begin_thread_write(&self, thread_id: &str) -> Result<Transaction<'_, Postgres>, ToolError>;
    /// Space and membership checked; no run lock.
    pub async fn begin_read(&self) -> Result<Transaction<'_, Postgres>, ToolError>;
}
pub struct ToolCall { pub name: String, pub args: Value, pub execution_id: String,
    pub effect_id: Option<String>, pub effect_key: String, pub observer: Option<Arc<dyn AgentToolExecutionObserver>>,
    pub previously_started: bool }

// bins/worker/src/run_tools/reply.rs
pub struct ToolReply { pub value: Value, pub images: Vec<ToolImage>, pub stored: Option<Value>, pub store_effect: bool, pub finish: Finish }
pub enum Finish { Continue, EndTurn, Pause }       // Pause: the run already waits; the turn stops
pub enum ToolError {
    Refused { code: &'static str, message: String }, // never ran; the code is logged, the text is not
    Failed(String),                                  // ran and failed; the model reads the text
    Unknown,                                         // may have happened; settled as uncertain
    RunLost,                                         // lease or run gone; the turn stops, nothing is written
    Storage,                                         // database trouble; logged by class only
}
```

A tool's result is at most what its own package says; the runtime cuts every text result to 12,000 characters (TOOL-3). `stored` is what goes into `external_effects.result` when it must differ from `value` (no images, no secret). `store_effect` defaults to `true`; when a handler already released its claim back to `intended` or `approved` (e.g. partial broadcast in MSG-17 C9), it sets `store_effect: false` so the executor returns `value` without marking the effect `completed`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| T1-1 | The registry is built per run, after the context is loaded and before the model is called. Order offered to the model: built-in registration order, then sources. | `runs/tools/run-tools.ts:85-140` |
| T1-2 | A static name registered twice is a start-up error of the worker. A source tool whose name equals a built-in is dropped and logged by name. | `run-tools.ts:358-365` |
| T1-3 | `offer` decides per run. `Hidden` tools are not mentioned. `Unavailable(text)` goes to `AgentRunRequest.unavailable_tool_reasons[name]`. | `run-tool-selection.ts:428-457` |
| T1-4 | A call for a name that is not offered never reaches its handler, whatever name the model sends: `Refused tool_not_offered`, `"{name} is not available in this run."`; when a reason exists for the name, that reason is the message. | `run-tools.ts:303-307` |
| T1-5 | Checks in this order, first match answers: run aborted → `RunLost`; `state.handed_off` → code `stage_handed_off`, `"This stage was handed off. End the turn without more tool calls."`; tool disabled for the bot → code `tool_disabled`, `"This tool is disabled for this bot."`; not offered (T1-4). Reads `bots."disabledBuiltinTools"` from the context loaded at the start of the turn; stored names are trimmed, unknown names ignored, and the retired name is mapped as at the cited lines. | `run-tools.ts:260-307`; `contracts/src/bots/builtin-tools.ts:148-158` |
| T1-6 | Arguments are checked against `input_schema` before `prepare`: required fields, types, enums, string and array limits, `additionalProperties: false`. A failure is `Failed("Tool arguments are invalid: <field>: <reason>")` with the field path and no value. | `tools/lazy-tool-catalog.ts:466-484` |
| T1-7 | `prepare` may replace `args`, set `effect_request` (what an approval covers and what is stored), `card` (title and lines for the approval card), `held_for_approval`, `mandatory` (a person answers every time: payments, saved cards), `settings_change`, `ignores_allow_rules`. A refusal from `prepare` writes nothing. | `run-tool-request.ts:88-115` |
| T1-8 | Effect key: `"{run}:{tool}:{sha256 hex of stable JSON of args}"`; a later identical call in the same run appends `":{n}"`, n = 1, 2, … Occurrences are counted per run, tool and argument digest, in call order. | `core/src/node/approval-effect-key.ts:47-70`; `run-context.ts:551-592` |
| T1-9 | Stable JSON sorts object keys by UTF-16 code units at every depth. `stable_json_value` sorts by bytes: add a sort that matches for keys outside ASCII, with a test key pair `"\u{e000}"` and `"\u{10000}"`. Numbers print as JavaScript prints them (`1.0` → `1`, `1e21` → `1e+21`). | `approval-effect-key.ts:7-45` |
| T1-10 | `ReadOnly` tools that need no decision write no effect row and no audit row. Every other call writes one. | `run-tool-gate.ts:554-560` |
| T1-11 | Recording: look the key up. A row of another run or space → error `"Stored tool execution does not belong to this run."` and the turn fails. An existing row of this run is reused and event `effect.reconciled` with `{executionId: key, kind}` is appended. Otherwise insert `status = 'intended'`, `request = effect_request`, under the lease check. Two workers inserting the same key: the loser re-reads and takes the reuse path. | `lifecycle/run-effects.ts:188-218, 322-337` |
| T1-12 | Reused row by status: `completed` → return its `result`, or `{"duplicate": true}` when null; `denied` → `{"error": DENIED}` (T1-15), or the expiry result when `result.expired` is true; `approved` → claim and run; `intended` → decide again; `executing` → when the tool has `recover`, ask it first: a result completes the row, it must never start an un-idempotent action again (only a status lookup or provider call with the same `Idempotency-Key`, e.g. BIL-19 `service_call`, is allowed); otherwise settle as uncertain (T1-14); `uncertain` → its `result`. A returned row never runs the tool again. | `approvals/approval-effect.ts:456-485` |
| T1-13 | Claim before running: `UPDATE … SET status='executing' WHERE id=$1 AND status=$from` in the transaction that checks the lease. Zero rows: read the row again and apply T1-12. Allowed moves are exactly: intended → approved, denied, executing, completed; approved → executing; executing → completed, uncertain, intended, approved (for a partial handler releasing an approved claim). Put this table in `external_effects.rs` and build every `WHERE status` from it. | `run-effects.ts:340-362`; `core/src/runs/external-effect-status.ts:14-23` |
| T1-14 | Uncertain: `executing` → `uncertain` with `result = {"error": "The earlier {tool} execution was interrupted, so its outcome is unknown. It was not replayed to avoid a duplicate side effect. {verify}", "uncertain": true}`. `{verify}` is one of the three sentences at the cited lines, chosen by tool name. | `approval-effect.ts:490-540` |
| T1-15 | `DENIED` = `"The user denied this action. Do not retry or rephrase it; tell the user and ask what they want instead."` | `approval-effect.ts:432-433` |
| T1-16 | After a handler returns `Ok` or `Failed`: when `store_effect` is `false` (and the handler moved `executing` back to `intended`/`approved`), skip storing `completed` and return `value`; otherwise the result is stored with `executing → completed` (or `intended → completed` when it was never claimed). `Failed` is stored too: a failed call is not tried again under the same key. When storing changes no row, the model gets the uncertain text. | `run-effects.ts:364-378`; `run-tool-gate.ts:849-850`; `team-chat-tools.ts:554-563` |
| T1-17 | `Unknown`, a panic caught at the join, or `Storage` after the claim leave the row `executing`; the same turn answers with the uncertain text and settles it. `RunLost` writes nothing. | `run-tool-gate.ts:851-867` |
| T1-18 | Taint: when `tool_result_taints_run(name)` is true, set `state.tainted` after the handler has run, also when it failed. Replaying a stored result taints in the same way. A refused call does not. | `run-tools.ts:376-380, 394-410` |
| T1-19 | Decision point: one async trait `CallGate { async fn decide(&self, ctx, &PreparedCall, &EffectRow) -> Decision }`, `Decision::{Run{reviewed: bool}, Paused, Refuse{code, message}}`. The default `NoPersonGate` runs a call when `tool_requires_approval`, `tool_requires_explicit_approval`, `outside_run_tool_requires_approval(trigger, name)` and `held_for_approval` are all false. Otherwise it refuses: code `approval_unavailable`, `"{name} needs the owner's approval, which is not available yet."` and sets the row to `denied` with `result = {"refused": "unavailable"}`. TOOL-5 replaces the default. | new; places as in `run-tool-gate.ts:356-371` |
| T1-20 | Audit, for every call with an effect row that ran: `action "tool.call"`, actor `bot`/id/name, target `tool`/name/`humanize_tool_name`, `outcome` `success` or `failure`, `runId`, `threadId`, `spaceId`, `spaceName`, `organizationId` of the space, metadata `{effectId, autoApproved}`. A refusal by the gate writes outcome `denied` with `{reason}`. | `runs/tools/run-tool-audit.ts:7-26`; `run-tools.ts:411-427` |
| T1-21 | An audit write never changes the tool's result. On failure log `audit.event.write_failed` with action, ids and outcome. Metadata keeps only strings, numbers, booleans and null. | `db/src/account/audit-events.ts:80-110` |
| T1-22 | A refusal logs `tool`, `code`, run, space, thread, bot and trigger. The message is not logged. | `turn/tool-refusal.ts:1-19`; `turn/tool-completion-audit.ts:180-200` |
| T1-23 | `RunSecrets::redact` replaces every known value by `[redacted]`. A value with line breaks also hides each line that has at least 16 characters and no white space. Overlapping matches become one; touching matches stay two. Matching is on the text as it is, with no case folding. | `core/src/messages/events.ts:683-746` |
| T1-24 | Calls of one model response run at the same time when all are `Parallel`; a `Sequential` call waits for the calls before it and blocks the calls after it. Results keep call order. | `runtime/pi/tools/pi-runtime-tools.ts:398-403` |
| T1-25 | A handler must stop when `ctx.signal` is aborted. The executor waits for it; it does not drop the future of a call that has been claimed. | `run-tools.ts:260` |

## Access

- The context is valid only for the run's own user, bot, thread and space. All ids come from the loaded scope, never from arguments.
- `begin_*` use `rakazo_db::tenant::Tenant { space_id, user_id }` and refuse a former member, a paused space and a space being deleted with `RunLost`.
- `begin_write` and `begin_thread_write` also require: run exists, `status = 'running'`, `"leaseFence" = fence`, `"leaseOwner" = owner`. Otherwise `RunLost`.
- A public API run without a row in `runs` (T5 keeps these) gets an empty registry. It has no space membership to act with.

## Transactions and order

- Lock order everywhere: space and membership (share) → thread (update) → worker copy → run. Never lock a thread after the run row. That is why there are two write helpers.
- Recording, claiming and completing are three separate short transactions. No transaction is open while a handler runs.
- A handler that changes only the database may complete its own effect in its transaction: `external_effects::complete_in(&mut tx, effect_id, from, value)`. Then change and receipt commit together. The executor sees the completed row and does not write again.
- No wake-up or notification before commit.

## Build steps

1. `secret_values.rs`: port T1-23. Check: cases for single, multi-line, overlapping, touching, empty list.
2. `external_effects.rs`: `EffectRow`, `EffectStatus`, `find_by_key`, `record_in`, `claim_in`, `complete_in`, `settle_uncertain`, `decide_in`, `denied_requests(run_id, kind)`. Check: transition table test over all 36 pairs.
3. `audit_events.rs`: `AuditEvent`, `record(pool, event)`, `record_in(tx, event)`. One INSERT … SELECT from `spaces`, so the organization and the space name are read in the statement.
4. `run_context`: return a `RunToolScope` next to the request. Add only missing columns to `scope.sql`: `organizationId`, `bots.name`, `bots."disabledBuiltinTools"`, `r."taskId"`, `t."groupId"`, `t."memberUserId"`, `r."clientNonce"`.
5. `context.rs`, `registry.rs`, `reply.rs`, `schema.rs`, `occurrence.rs`.
6. `execute.rs`: `RunToolExecutor::callback()` producing `ExecuteToolCallback`. It applies T1-5 to T1-25 in this order: refuse → schema → prepare → key → record → gate → claim → handler → store → taint → audit.
7. `probe.rs`, compiled only under `#[cfg(any(test, feature = "test-tools"))]` if the crate has such a feature, otherwise `#[doc(hidden)]` and not registered: a read-only and an effect tool for the tests.
8. `dispatch.rs`: on PostgreSQL build the registry per run and pass `request.tools`, `unavailable_tool_reasons`, `execute_tool`, `secrets`. Memory mode keeps `build_run_tools()`. Move code to `run_tools` so that `dispatch.rs` does not grow.
9. `mod.rs`: `fn register_areas(r, deps)` holds one line per area, in alphabetical order, between the comments `// areas:start` and `// areas:end`.

## Acceptance tests — `bins/worker/tests/pg_run_tools.rs`

1. A read-only tool returns its value; no effect row, no audit row (T1-10).
2. An effect tool: row `intended` → `executing` → `completed`, result stored, one audit row `success` (T1-11, 13, 16, 20).
3. Two identical calls in one run: two rows, second key ends with `:1` (T1-8).
4. Restart: a new attempt with the same call returns the stored result, the handler counter stays 1, event `effect.reconciled` exists (T1-11, 12).
5. A row left `executing` by a lost worker: the call is not run, the row is `uncertain`, the text matches (T1-14).
6. Handler fails: stored as completed with `error`, audit `failure`, and a repeat under the same key returns the same failure (T1-16).
7. Two workers race on one key: the handler runs once (T1-11, 13).
8. The lease is taken over between record and claim: the old worker writes nothing more and the handler does not run (T1-13, 17).
9. The run is cancelled while a handler runs: no result is written by the old attempt, and the row stays `executing` (T1-17).
10. Not offered, disabled, handed off, unknown name: exact code and text, no row (T1-4, 5).
11. Invalid arguments: exact prefix, no value in text or log, no row (T1-6).
12. A tool that needs approval is refused with `approval_unavailable`, the row is `denied`, the handler did not run, audit `denied` (T1-19).
13. A key that belongs to another run: the turn fails, the other row is unchanged (T1-11).
14. `begin_write` for a former member, a paused space, a deleted space, a wrong fence, a wrong owner: `RunLost`, nothing written.
15. `begin_thread_write` and `run_settlement` release at the same time, 50 rounds: no deadlock error.
16. Taint is set by a tainting tool that failed and is not set by a refused one (T1-18).
17. Secret values: in the audit metadata, log line and error text there is `[redacted]` (T1-23).
18. Parallel and sequential calls: start order and overlap as in T1-24, results in call order.
19. Keys equal the TypeScript ones for a fixture of ten argument objects (non-ASCII keys, nested arrays, `1.0`, `1e21`, empty object). Compute the expected values from the rule, not from the code (T1-8, 9).
20. Audit insert fails (revoked grant in the test schema): the tool result is unchanged (T1-21).
21. A public task run without a canonical row: empty tool list, the run completes as before.
22. Memory mode: the existing dispatch tests pass unchanged.

## Traps

- The canonical fence is an `int4` in `runs`; the copy's fence is an `int8` with a different value. Compare each with its own column.
- `external_effects.status` also holds media job states (`media_*`) and `runtime_checkpoint`. A status you do not know is an error for this run, not a reason to run the tool.
- A handler must not take its own pool connection while a context transaction is open: with a small pool two runs block each other.
- Do not use `tool_effect_receipts` as a second receipt on PostgreSQL. Two receipts can disagree.

## Open points

- Runs that TypeScript started before the switch may hold effect rows with older key forms (`run-effects.ts:220-320`). Not ported: current TypeScript writes the same key as T1-8. Drain old runs before the switch.
