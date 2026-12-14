# CON-17 · The catalog behind "search, load, execute": many connected tools without sending them all

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing |
| Grade | B |
| Size | about 900 new lines without tests; pure functions, no database, no network |
| Files you may create or edit | `crates/core/src/connector_tool.rs`, `crates/core/src/lazy_catalog.rs`, `crates/core/src/lazy_catalog/{definitions,rank,coerce,arguments}.rs` with unit tests in the same files |
| Shared lines | `crates/core/src/lib.rs`: `pub mod connector_tool; pub mod lazy_catalog;` |

## Scope

The shape of a connector tool that all connector packages (CON-7, CON-13, CON-15, CON-21) return, and the catalog that a connector offers instead of its tools when it has more than 20: three tools `<prefix>_search_tools`, `<prefix>_load_tool`, `<prefix>_execute_tool`.

Not here: `find_tool` and `use_tool` (TOOL-4). TOOL-4 cites the same ranking and the same conversion of arguments; it calls `rank_entries` and `coerce_args` of this package instead of writing them again.

## Today in Rust

- `crates/core` has no such module. `crates/adapters/src/agent_runtime.rs` `ConnectorTool` (line 390) has no route; keep it, CON-18 converts.
- `crates/adapters/src/connectors.rs` `search_tools` (726) is a search for the fixture connector with other rules. Do not use it, do not change it.

## Contract

```rust
// connector_tool.rs
pub struct ConnectorRoute { pub connector_id: String, pub resource_id: Option<String>, pub resource_revision: Option<Value>,
    pub tool_name: String, pub connection_id: Option<String>, pub catalog_group: Option<String>, pub app_uri: Option<String> } // serde camelCase, None left out
pub struct ToolBatch { pub items: String, pub action: String, pub arguments: String, pub accepts_single: bool,
    pub approval_scope: Option<Arc<dyn BatchApprovalScope>>, pub outgoing_drafts: BTreeMap<String, OutgoingDraft> }
// connection id, name, revision; resolve(paths, signal) -> Option<binding>; implemented in CON-13, left out of serde
pub trait BatchApprovalScope: Send + Sync { .. }
pub struct OutgoingDraft { pub kind: DraftKind, pub source: String, pub keys: BTreeMap<String,String>, pub defaults: Map<String,Value>,
    pub recipient_alias: Option<String>, pub post_link: Option<String> }
pub struct ConnectedTool { pub name: String, pub previous_name: Option<String>, pub label: Option<String>, pub description: String,
    pub input_schema: Value, pub read_only: Option<bool>, pub explicit_approval: bool, pub tool_discovery: bool,
    pub batch: Option<ToolBatch>, pub outgoing_draft: Option<OutgoingDraft>, pub route: ConnectorRoute }
// lazy_catalog.rs
pub const DIRECT_TOOL_LIMIT: usize = 20;
pub struct CatalogEntry { pub id: String, pub group: String, pub tool: ConnectedTool }
pub fn catalog_entries(tools: Vec<ConnectedTool>) -> Vec<CatalogEntry>;
pub fn lazy_catalog_tools(prefix: &str, connector_id: &str, label: &str, entries: &[CatalogEntry]) -> Vec<ConnectedTool>;
pub enum Control { Search, Load, Execute }
pub fn control_of(route: &ConnectorRoute) -> Option<Control>;
pub fn answer_control(control: Control, args: &Map<String,Value>, entries: &[CatalogEntry], with_schemas: bool) -> Result<ControlAnswer, CatalogError>;
pub enum ControlAnswer { Result(Value), Run { tool: ConnectedTool, args: Map<String,Value> } }
```

`CatalogError` has the variant `UnknownTool`; callers tell it apart by the variant, not by its text.

## Behaviour

`L` = packages/adapters/src/tools/lazy-tool-catalog.ts, `F` = the file beside it, `lazy-tool-catalog.tool-definition.ts`.

### Entries and the three tools

| Id | Rule | TS |
|---|---|---|
| E1 | Id of an entry: without `resourceId` the tool name, else `<resourceId>[:<connectionId>]:<toolName>`, the last two percent-encoded like `encodeURIComponent`. | L:631-635; approvals/approval-effect.ts:332-335 |
| E2 | Group: `catalogGroup` trimmed, cut to 200, else `other`. | L:637-641 |
| E3 | Left out: id over 500 characters, name empty or over 500, or a raw name over 200 (for connector `installed` counted without the prefix `installed__<id>__`). | L:82-103 |
| E4 | Short name: the route's `toolName` trimmed, else the tool name. | L:643-647 |
| E5 | `catalog_group_label(name, kind, id)`: the trimmed name cut to 200, else `<kind>-<first 8 of id or "unknown">`. | L:105-114 |
| E6 | `catalog_tool_prefix`: `mcp` → `connectors`, any other connector its own id. | approval-effect.ts:323-326 |
| E7 | Definitions, texts, schemas, limits and read-only marks of the three tools word for word. Search and load are read-only, execute is not marked. Their routes have no `resourceId` and the tool names `__catalog_search`, `__catalog_load`, `__catalog_execute`; that pair is how `control_of` knows them. | F:24-91; L:72-80 |
| E8 | The search description carries the index of names when it fits (at most 200 names and 2,048 bytes), else the sources with their counts and, behind them, the names of those sources that still fit one after another. | F:30-35, 93-117 |
| E9 | Index: groups sorted, names sorted and without repeats. | L:649-662 |

### Search

| Id | Rule | TS |
|---|---|---|
| S1 | Query and group cut to 200 characters and trimmed. `limit` 1–10, whole, default 10; not a number → 10. | L:123-142 |
| S2 | A query that is only the name of a source, and not the exact name of a tool, is taken as the group. | L:130-137 |
| S3 | A group matches exactly, else without case. | L:244-250 |
| S4 | No query, no group: `{index}`, or over the budget `{groups:[{group,count}], hint}`. No query, a group: `{group, names}`, over the budget `{group, count, hint}`, unknown `{group, names: [], error}`. Texts verbatim. | L:150-179 |
| S5 | With a query: best hits (R1). When all words matched: `{tools}`; otherwise `{tools, groups, hint}`. | L:181-190 |
| S6 | A hit is `{id, name, description (first 500), readOnly}`. With schemas also `inputSchema`; then entries with a schema over 100,000 bytes are left out, an empty query lists the first ones by short name, and the answer is always `{tools}`. | L:121, 144-149, 192-200 |

### Ranking (`rank_entries(entries, query, limit) -> {hits, complete}`)

| Id | Rule | TS |
|---|---|---|
| R1 | Words are runs of letters and digits of any script, lower case. Exact tool name or short name ranks above all. Each word takes the best field it matches: name 3, group 2, description 1. | L:670-717 |
| R2 | A word matches the start of a word. Only when nothing matches every word this way, all are scored again with "contains". | L:208-220 |
| R3 | Kept are only entries with the highest number of matched words, sorted by score, name, id. `complete` = that number is the number of words. | L:221-232 |
| R4 | `entry_score(entry, query)` for one entry by the same rules. | L:234-242 |

### Load and execute

| Id | Rule | TS |
|---|---|---|
| L1 | By exact id. Else by tool name, short name, or `<group><sep><name>` with the separators `:` `/` `__` `.`, group without case, name also percent-decoded: exactly one match is taken; several → `Tool name is ambiguous; use one of these ids: ` + the first five ids; none → `Tool is unknown or not authorized for this bot. Use the exact id returned by search.` | L:252-315 |
| L2 | Schema over 100,000 bytes → `Tool schema is too large`. | L:317-325 |
| L3 | Load answers `{id, name, description (first 20,000), inputSchema, readOnly}`; `id` is the one asked for, with schemas the entry's own. | L:580-592 |
| L4 | Execute: `arguments` must be an object, else `Tool arguments must be an object`. They are checked as sent; only if that fails they are converted (C1) and checked again. The result is `Run`. | L:327-356 |
| L5 | A failed check: `Tool arguments are invalid: ` + field path and reason, never the value. `patternProperties` together with `additionalProperties: false` → `Tool schema is unsupported: patternProperties with additionalProperties false`. Defaults of the schema are filled in. | L:466-484 |

### Conversion of arguments (`coerce_args`)

| Id | Rule | TS |
|---|---|---|
| C1 | Number or boolean → text where only a string is allowed; text → boolean for `true`/`false`, → integer or number for a plain number. Followed through `properties`, `items`, local `$ref`, `anyOf`/`oneOf`. Everything else stays. | L:363-464 |
| C2 | A number is turned into text only if it prints exactly: safe integers (±2^53−1), or fractions below 1e21. | L:388-391, 430-435 |
| C3 | Union: if one alternative fits the value as it is, nothing is changed; else the first alternative that changes it. | L:410-428 |
| C4 | Limits: depth 32, 10,000 steps in one pass. | L:401-405 |
| C5 | Local references may point anywhere inside the schema (`#/properties/a/anyOf/0`), with `~0`, `~1` and percent-encoding; cycles must end. | L:367-383, 498-562 |

### Names of installed tools

| Id | Rule | TS |
|---|---|---|
| N1 | `installed__<install id>__<name>` when the name appears twice (without case), equals a reserved name, or already starts with `installed__`. A tool without a resource id keeps its name. | L:598-629 |

## Access, transactions

None. The caller gives only entries this bot may use.

## Build steps

1. `connector_tool.rs`.
2. `definitions.rs` (E1–E9), `rank.rs`, search. Check with every case of `lazy-tool-catalog.test.ts`.
3. `arguments.rs`: the keywords `type` (also a list), `properties`, `required`, `additionalProperties`, `items`, `prefixItems`, `enum`, `const`, `anyOf`, `oneOf`, `allOf`, `not`, number, string, array limits, `pattern` left unchecked, local `$ref`, `default`. If TOOL-1's `bins/worker/src/run_tools/schema.rs` exists, move its code here and let it call this module; one checker, not two.
4. `coerce.rs`.

## Acceptance tests

1. 250 tools in 3 groups: summary with counts, no index; 12 tools: index. Exactly 2,048 bytes fits, one more does not. (E8)
2. Query `linear` is the group `Linear`; `Create Issue` across two groups; `tool_1` finds `tool_1` and `tool_10`, `tool_10` first only for its own name; `mail` finds `gmail` only when nothing starts with it. (S2, S3, R1–R3)
3. Every answer shape of S4, S5 with its text. (S4, S5)
4. Names `pc-files:read_file`, `pc-files/read_file`, `PC-Files__read_file`; two matches; unknown. (L1)
5. `{"id": 5}` where text is expected; `"5"` for an integer; `"05x"`; 12345678901234567890; union with text allowed. (C1–C3)
6. A schema that refers to itself; a reference with `~1`; 10,000 nested unions end within a second. (C4, C5)
7. Valid arguments are returned unchanged, with defaults added. (L4, L5)
8. The error text of a failed check does not contain the value. (L5)
9. Installed names: two installs with `search`, one named like a built-in tool, one starting with `installed__`. (N1)

## Traps

- `localeCompare` sorts differently from bytes: compare lower-cased text first, then the text itself, and say in a comment that only the display order can differ.
- Cuts are in UTF-16 units in TS. Cut by characters here; never in the middle of a character.
- `resourceRevision` is a number for MCP servers and text for accounts: keep it a `Value`.

## Open points

- `pattern` is not checked because no regular-expression crate is a direct dependency. The provider checks it. Say so in the report.
