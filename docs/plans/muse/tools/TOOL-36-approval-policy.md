# TOOL-36 · Who decides about a tool call: the rules as pure functions

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T6 (`trusted_link_site.rs` and its suffix list in main). Nothing else; can run beside TOOL-1. |
| Before the run (coordinator) | `crates/core/Cargo.toml` gets `serde_json = { workspace = true }` and `url = "2.5"` (both already in `Cargo.lock`). |
| Grade | B (pure code, but every approval is decided by it). Ari or Opus writes `crates/core/tests/approval_policy.rs` before the run. |
| Size | no procedure · about 900 new lines |
| Files you may create or edit | new: `crates/core/src/approval_policy.rs`, `crates/core/src/approval_rules.rs`, `crates/core/src/sites.rs`, `crates/core/src/review_predicates.rs`, `crates/core/src/data/public_suffixes.dat`; edit: `bins/api/src/trusted_link_site.rs` (becomes a call into `rakazo_core::sites`) |
| Shared lines | `crates/core/src/lib.rs`: the four `pub mod` lines |

## Scope

Saved-rule resolution, the plan of the gate, batch calls, the site of an address, the sites named in a text, the predicates that send a call to the automatic review, and the label and choices of a rule. No database, no network, no tool.

Not here: loading rules (ACC-5), the gate with its card (TOOL-5), the review itself (TOOL-7).

## Today in Rust

- `crates/core/src/approvals.rs` has the name classifiers. Reuse them; do not copy a list. Its header names what is missing: that is this package.
- `bins/api/src/trusted_link_site.rs` (T6) holds the public-suffix matcher, `url_site` and `trusted_link_suffixes.dat`. Move matcher and data to `crates/core/src/sites.rs` and `data/public_suffixes.dat`; leave `url_site` in the API file as a one-line call, with its tests unchanged.
- `crates/contracts/src/integrations.rs` has `ActionApprovalRule`, its enums, `EffectiveApprovalTarget`, `ApprovalMode` and `parse_connection_tool_rule_value`. Use these types. `bins/api/src/rpc_routines2.rs` has `approval_rule_target_key`, `approval_mode_from_preference` and `approval_preference_from_mode`: copy their meaning here, do not edit that file.

## Contract

```rust
// approval_policy.rs
pub struct ActionRef<'a> { pub name: &'a str, pub aliases: &'a [String], pub connector_kind: Option<&'a str>,
    pub read_only: Option<bool>, pub connection_id: Option<&'a str>, pub connection_revision: Option<i64> }
pub struct Wrapper<'a> { pub name: &'a str, pub aliases: &'a [String], pub connector_kind: Option<&'a str>, pub force_ask: bool }
pub enum RuleSource { RequireApproval, AlwaysAllow, StaleConnection, Deny, Default }
pub enum RuleDecision { Ask, Allow, Deny }
pub struct Resolved { pub decision: RuleDecision, pub source: RuleSource,
    pub matching: Vec<PolicyRule>, pub decisive: Vec<PolicyRule> }
pub fn resolve_for_tools(tools: &[ActionRef], wrapper: Option<&Wrapper>, site: Option<&str>, rules: &[PolicyRule]) -> Resolved;
pub struct PlanInput { /* the fields of P10 */ }
pub enum Plan { Ask, Allow, Judge, Deny }
pub fn plan_action_gate(input: &PlanInput) -> Plan;
pub fn batch_actions(shape: &BatchShape, args: &Value) -> BatchActions; // actions, complete
pub fn repeats_denied_action(tool: &str, args: &Value, denied: &[Value]) -> bool;
// sites.rs
pub fn url_site(input: &str) -> Option<String>;
pub fn normalized_http_url(input: &str) -> Option<String>;
pub fn sites_in_text(text: &str) -> BTreeSet<String>;
```

`PolicyRule` is `{effect, match_kind, match_value}`.

## Behaviour

Paths below `packages/core/src/`.

| Id | Rule | TS |
|---|---|---|
| P1 | Match by kind, values compared without case: `tool` by the name or an alias; `connector` by the connector kind; `category` by P3; `site` only when a site is given. Any other kind matches nothing. | `runs/action-approval.ts:599-626, 699-703` |
| P2 | `connection_tool` matches when the parsed value names the same connection id and its path equals the tool name exactly (case counts). An `always_allow` whose revision differs from the live one is "stale". When the call has a connection id, every other `always_allow` rule is ignored. | `action-approval.ts:689-699` |
| P3 | Category `email`: connector kind gmail, outlook or microsoft_outlook, or a name that contains `send…mail`, `gmail_send`, `outlook_send`. Category `purchase`: kind stripe, shopify, paypal, square, or a name with purchase, `pay_`, charge, checkout, `buy_`. Both only when the tool itself needs approval by its name. | `action-approval.ts:574-591` |
| P4 | A `deny` rule that is not for a site also matches `composio_remote_workbench` and `composio_remote_bash_tool`. | `action-approval.ts:597-612` |
| P5 | Site value `*` covers every site. An `always_allow` for `*` covers only `web_fetch`; block and ask for `*` cover every tool that sends to a site (`web_fetch`, `paid_request`). | `action-approval.ts:530, 551-572` |
| P6 | Specificity: one site 4, `*` 3, connection_tool 4, tool 3, connector 2, category 1. | `action-approval.ts:628-644` |
| P7 | One action: no match → allow/`default`. Any `deny` → deny, whatever else matches. Then a stale allow → ask/`stale_connection`. Then only the most specific rules count: an ask among them → ask, otherwise allow/`always_allow`. `decisive` holds the rules that decided an ask or block, most specific only. | `action-approval.ts:677-739, 665-670` |
| P8 | Several actions: the strictest wins in the order deny, stale, ask. The result is allow/`always_allow` only when every action is. The wrapper takes part only when it denies, or when it asks and `force_ask` is set. `matching` is the union. | `action-approval.ts:781-834` |
| P9 | Batch: items at `args[items]`; not an array counts as one item only with `accepts_single`. Names are trimmed (not with a scope) and unique. `complete` is false for an empty list or an item without a name. | `action-approval.ts:755-774` |
| P10 | Plan, in this order: rule deny → Deny. Mode never: steerable or stale → Deny, else Allow. `purchase` or `mandatory` → Ask. Rule ask → Ask. `review` = Judge when the mode is auto and a checker is configured, else Ask. New destination → `review`. Source always_allow → Allow. Consequential → `review`. Review-only → Judge when `review` is Judge, else Allow. | `action-approval.ts:869-903` |
| P11 | Verdict to decision: pass → allow; ask → ask; error → ask when consequential, else allow. | `action-approval.ts:906-913` |
| P12 | Mode: `skipApprovals` → never; else `enabled` → auto; else ask. Back: auto → `(true,false)`, never → `(false,true)`, ask → `(false,false)`. | `action-approval.ts:843-856` |
| P13 | Repeat of a denied action: `attach_file` repeats only for the same kind (screenshot or file); `COMPOSIO_MULTI_EXECUTE_TOOL` only with a shared inner slug (trimmed, upper case); any other tool always. | `action-approval.ts:221-244` |
| P14 | Site of an address: trimmed, http or https only, host in lower case without a final dot; an IP address is its own site; otherwise the registrable domain with private suffixes (`alice.github.io` is its own site); a host without one is its own site. | `primitives/egress.ts:12-53` |
| P15 | Sites in a text: first every `http(s)://` link up to white space or one of `<>"'` or a backtick, with the characters `.,;:!?)]}*~` cut from its end. Then links and mail addresses are replaced by a space, and bare domain names count when their suffix is on the list. Non-ASCII names are compared in ASCII form. No regex crate: write scanners. | `egress.ts:60-88` |
| P16 | Review after outside text: memory and skill saves (`remember`, `save_memory`, `suggest_team_learning`, `skill_create`, `skill_update`). | `action-approval.ts:381-397` |
| P17 | Kind of a lasting write: none for a new site or an action on the own computer; memory; routine for `schedule_create`, `create_child_routine`, and `schedule_update` that writes the prompt or events; instructions for `update_bot` with instructions and without an offset. | `action-approval.ts:408-433`; `runs/given-arguments.ts:2-15` |
| P18 | What can send data off the own computer: `shell`; `browser_navigate`; `open_path` with a link; `browser_act` with fill, type or upload; `computer_act` with type, key or a uri; `launch_app` with a uri; `show_products` with links. "page" cases do not need a review when the site was given. A click before typing makes the page unknown. | `action-approval.ts:436-506`; `runs/show-products-links.ts:4-15` |
| P19 | Site that an "always" answer saves: only for `web_fetch` and `paid_request`; `always_any_site` → `*` for `web_fetch`, nothing otherwise; else the site of `request.url`. | `action-approval.ts:536-545` |
| P20 | Rule helpers: target key, effect choices (no choice for a category; no allow for a tool that asks every time), `applies` (mode never honours only blocks), app-tool key `app-tool/` + JSON `[connectorId, resourceId, toolName]`, name and aliases of a connector tool, label, title escape characters. | `runs/approval/approval-rule-settings.ts:16-35, 91-158`; `action-approval.ts:919` |
| P21 | A card is an approval card when it is an `ask` with `approvalEffectId` and its actions contain `allow` and `deny` and nothing but `allow`, `always`, `deny`. | `action-approval.ts:937-949` |

## Access

None: pure functions. Callers pass only the rules of the run's own user.

## Transactions and order

None.

## Build steps

1. `sites.rs` with the moved matcher. Check: the API tests of T6 stay green; P14, P15 cases.
2. `approval_rules.rs` (P12, P20, P21). 3. `approval_policy.rs` (P1–P11, P13, P19). 4. `review_predicates.rs` (P16–P18).

## Acceptance tests

Take every case from `packages/core/src/runs/action-approval.test.ts` and `packages/core/src/primitives/egress.test.ts` that concerns a function above; name the source line in the test. In addition:

1. A table over all 3 modes × 5 sources × the flags of P10 with the expected plan, written from the rule text.
2. For random rule lists: one added deny never loosens a result; order of rules does not change the decision (`action-approval.property.test.ts`).
3. Site: `https://a.b.ck/`, `co.uk`, an IPv6 address with a port, a trailing dot, an upper-case host, `ftp:`.
4. Text: a mail address, a domain inside the path of a link, a link in brackets, two sites in one line, a Chinese comma after a domain.

## Traps

- "Most specific wins" applies only after deny and stale. An allow for one site does not beat a block for the tool.
- `connector_tool_requires_approval(name, read_only)`: a declared read never loosens the name check.
- Do not add a dependency on a suffix crate; the list is in the repository.

## Open points

- Who renews the suffix list is not decided. Keep the version line at the top of the file.
