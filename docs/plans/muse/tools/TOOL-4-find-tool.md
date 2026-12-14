# TOOL-4 · Which tools a run gets, and how the bot finds the rest

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-3, CON-17 (`rakazo_core::lazy_catalog::{rank_entries, coerce_args}`) |
| Grade | B |
| Size | about 1,150 new lines |
| Files you may create or edit | new: `bins/worker/src/run_tools/{selection,find_tool,use_tool,catalog_search}.rs`, `crates/core/src/tool_search.rs`; edit: `bins/worker/src/run_tools/{registry,execute}.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: modules and `find_tool::register` · `crates/core/src/lib.rs`: `pub mod tool_search;` |

## Scope

The common conditions under which a tool is offered (`RunShape`), the split into listed and held-back tools, the tools `find_tool` and `use_tool`, search over held-back tools and over further sources, and loading the schema of a found tool.

Not here: the conditions that belong to one tool only (its own package sets `offer`), the connector catalog itself (CON-7), the app catalog (CON area), paid services (billing). They plug in through `ToolSearchSource`.

## Today in Rust

- Nothing selects or searches tools. `ToolSpec.listing` and `offer` come with TOOL-1; until now every offered tool is sent to the model.
- `crates/adapters/src/pi_loop/names.rs` (TOOL-3) makes wire names unique.
- `crates/core/src/lazy_catalog/` (CON-17) provides `rank_entries` and `coerce_args`; reuse them instead of writing a second copy.

## Contract

```rust
// selection.rs
pub struct RunShape { pub computer: bool, pub page_browser: bool, pub group: bool, pub private_chat: bool,
    pub helper: bool, pub messaging_channel: bool, pub created_run: bool, pub background: bool,
    pub voice_call: bool, pub fleet_management: bool, pub owner_started: bool, pub follow_ups: bool }
pub fn shape(ctx: &RunToolContext) -> &RunShape;        // computed once per run
pub fn standard_offer(name: &'static str) -> OfferFn;    // rules S1–S8; an area combines it with its own
// find_tool.rs
pub trait ToolSearchSource: Send + Sync {
    fn label(&self) -> &str;
    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFuture<'a, Result<SourceHits, ToolError>>;
    fn find<'a>(&'a self, ids: &'a [String]) -> BoxFuture<'a, Result<SourceHits, ToolError>>;
}
pub struct ToolSearchHit { pub id: String, pub name: String, pub description: String,
    pub input_schema: Option<Value>, pub next: NextStep, pub details: Map<String, Value> }
pub enum NextStep { UseTool, ConnectApp, ServiceCall }
impl ToolRegistrar { pub fn search_source(&mut self, make: SourceFactory); } // per run, may answer None
```

## Behaviour

Paths below `packages/adapters/src/`.

| Id | Rule | TS |
|---|---|---|
| T4-1 | Selection rules for built-in tools, in the order of the cited function. Each rule names its tools; copy the name lists into `selection.rs` as constants. | `runs/tools/run-tool-selection.ts:198-404` |
| T4-2 | A helper run hides the list at 157–170. A private chat hides 188–196. A run started by the creation of the bot keeps only what 140 allows; background runs drop 143–152. | `run-tool-selection.ts:140-196` |
| T4-3 | Tools that belong to a computer (466–479) and the page browser (459–463) are offered only when that part exists; otherwise the reasons at 428–457 are given. | `run-tool-selection.ts:428-479` |
| T4-4 | Tools switched off for the bot are not offered and not found by a search. | `run-tool-selection.ts:198-230`; `tools/builtin-tool-bridge.ts:119` |
| T4-5 | Own-prompt-only tools (97–103) are offered only where the prompt explains them. | `run-tool-selection.ts:97-103` |
| T4-6 | Listed tools are the core names at 32–73. A tool with `Listing::Deferred` is held back when the run has `find_tool`. A run without `find_tool` (helper with few tools) lists everything it is offered. `find_tool` is added only when something is held back or `service_call` is listed; `use_tool` only when something is held back or a listed connector tool has a route. | `builtin-tool-bridge.ts:32-119` |
| T4-7 | `find_tool` and `use_tool`: names, descriptions and schemas verbatim. They are always listed and cannot be switched off. The description names the areas that are present in this run (77–100). | `tools/builtin.tool-definition.ts:48-85`; `builtin-tool-bridge.ts:77-100` |
| T4-8 | `find_tool` by `query`: up to 3 built-in hits from the held-back list are put beside up to 5 hits from the sources; all are ranked together; at most 5 are shown. By `names`: exact ids, with no ranking. An empty query and no names is an error text. | `builtin-tool-bridge.ts:121-202`; `tools/tool-search/tool-search.ts:19-46` |
| T4-9 | Rank: exact id or name (no case) first; then score, then number of matched words, then the order of arrival. The scoring of words is ported as it is. | `tool-search.ts:53-81`; `tools/lazy-tool-catalog.ts:686-717` |
| T4-10 | A hit is shown as `{next, name or app or service: id, title?, description?, inputSchema?, …details}`; `title` only when it differs from the id. | `tool-search.ts:84-96` |
| T4-11 | A source that fails or reports "incomplete" does not end the search: its label goes into `unavailableSources`, and the result says which source did not answer. | `tool-search.ts:26-45`; `builtin-tool-bridge.ts:202-269` |
| T4-11a | Result of `find_tool`: `{tools, unavailable?, unknown?, unavailableSources?, hint?}`; with no hit the hint is `"Pass names from this tool's list or other words."`. Connector tools that are listed directly are searched too. | `builtin-tool-bridge.ts:172-183, 257-268` |
| T4-12 | Sources per run: connector held-back tools; apps to connect only when `connect_app` is offered; paid services only when `service_call` is offered. `source: "paid_services"` asks only that source with its own limit; without it the answer is `{hits: [], unavailableSources: ["paid services"]}`. | `runs/tools/run-tool-search.ts:18-73` |
| T4-13 | Hits with text from outside (connector tools, services) taint the run; built-in hits and the deployment's own app catalog do not. | `run-tool-search.ts:31-36` |
| T4-14 | Connector tools: at most 20 are listed directly; more are held back. Schemas sent for one selection are at most 100,000 bytes together; what does not fit is named as left out. | `lazy-tool-catalog.ts:116-284` |
| T4-15 | `use_tool {name, arguments}` runs exactly the named tool: the call is replaced by the inner call **before** T1-5, so refusal, schema, decision, receipt and audit all see the inner name. An inner `find_tool` or `use_tool` is refused. An unknown name answers with the reason at 146–153, and without one with `"{name} is not available. Use a name find_tool lists."`. Missing `arguments` count as `{}`. A held-back connector tool runs through its catalog route. | `runtime/pi/tools/pi-runtime-use-tool.ts:20-64`; `builtin-tool-bridge.ts:146-153` |
| T4-16 | Arguments may arrive as a JSON string; they are parsed once. Values are converted to the schema's types as in the cited function before they are checked. | `lazy-tool-catalog.ts:397-484` |
| T4-17 | `use_tool` is always sequential, whatever the inner tool's `ToolOrder` is. | `pi-runtime-use-tool.ts:20-21` |
| T4-18 | A name that a search has shown may also be called directly; a name that was never offered may not. | `builtin-tool-bridge.ts:172-183` |

## Access

Only what `offer` allows for this run can be found or used. A search never reveals the name of a tool that is switched off, hidden or belongs to another person's connections.

## Transactions and order

No database writes. Search sources run at the same time, each with the run's abort signal.

## Build steps

1. `tool_search.rs`: scoring, ranking (calling `CON-17` `rank_entries`), shown form. Check with the cases of `tool-search.test.ts` and `lazy-tool-catalog.test.ts`.
2. `selection.rs`: `RunShape` from the context, `standard_offer`. Check T4-1 to T4-5 as a table test over the run kinds.
3. `find_tool.rs`, `catalog_search.rs`, then `use_tool.rs` (calling `CON-17` `coerce_args` for T4-16) as a rewrite step in `execute.rs` before T1-5.

## Acceptance tests — `bins/worker/tests/run_tool_search.rs`

1. Table of run kinds (own chat, group, helper, created, routine, webhook, private chat, call) with the tools offered; take the expected lists from `run-tool-selection.test.ts`.
2. A held-back tool is found by its words, shown with its schema, and used through `use_tool`; the effect row has the inner name.
3. A disabled tool is neither found nor usable, also by exact name.
4. `use_tool` with a tool that needs approval is refused or asks exactly as a direct call.
5. One source fails: the hits of the others are shown and the label is listed.
6. Hits from outside taint; built-in hits do not.
7. 25 connector tools: held back, the search finds the 25th.
8. `use_tool` in `use_tool`, arguments as a string, wrong types.

## Traps

- The rewrite must come first. If `use_tool` were decided under its own name, the inner tool would run without its decision.
- The model sees wire names (TOOL-3); `find_tool` shows and accepts the tool's own name.

## Open points

- The word lists of T4-1 change with each TS release. Compare once more with the TS commit that is live when this package runs.
