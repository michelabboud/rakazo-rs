# ACC-5 · Approval rules and the approval mode of an account or a space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1; `rakazo-contracts` as a dependency of `crates/db` (README, decision 1) |
| Grade | **C** (approvals): acceptance tests 1 to 9 exist before the run |
| Size | 6 procedures, 1 repository that the tool runtime (TOOL-5, TOOL-7) and ACC-23 also use; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/settings_scope.rs`, `crates/db/src/approval_settings.rs`, `bins/api/src/rpc_approvals_pg.rs`, `bins/api/tests/pg_approval_settings_acceptance.rs`, `crates/contracts/src/approval_rule_value.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod settings_scope; pub mod approval_settings;` · `crates/contracts/src/lib.rs`: `pub mod approval_rule_value;` · `bins/api/src/lib.rs`: `mod rpc_approvals_pg;` · `rpc_account_pg.rs` `dispatch`: the six procedures · `pg_procedures.rs`: the same six |

## Scope

`/rpc/approvalRules/effective`, `/rpc/approvalRules/list`, `/rpc/approvalRules/set`, `/rpc/approvalRules/remove`, `/rpc/autoReview/get`, `/rpc/autoReview/set`. The repository functions that find which copy of a setting applies and that lock the member's settings: ACC-6 uses them as well.

Not in it: deciding a tool call with the rules, the approval card, "always allow" on a card (TOOL-5; it calls `save_standing`), switching a space to its own copy (ACC-6), the tool that suggests a rule (ACC-23), which models can check an action (`checkerAvailable`, see G3).

## Today in Rust

- In memory: `bins/api/src/rpc_routines2.rs` handlers 901-1010. Pure logic there that is right and must be reused: `approval_rule_target_key` (301), `parse_connection_tool_rule_value` (above it), `approval_mode_from_preference` (409), `approval_preference_from_mode` (420). Move these four and what they need into `crates/contracts/src/approval_rule_value.rs`, so that `crates/db` can use them (it needs the path dependency `rakazo-contracts`, see README; `rakazo-core` has no `serde_json` and is not the place), and re-export them from `rpc_routines2.rs` with `pub use`, so that nothing else changes.
- `crates/core/src/approvals.rs:396` `tool_allows_standing_approval`.
- Nothing reads or writes the four tables yet.

## Tables

| Table | Columns |
|---|---|
| `user_action_approval_rules` | `id`, `userId`, `effect`, `matchKind`, `matchValue`, `createdAt`; unique (`userId`,`effect`,`matchKind`,`matchValue`) |
| `action_approval_rules` | `id`, `spaceId`, `createdByUserId`, `effect`, `matchKind`, `matchValue`, `createdAt`; unique over the five |
| `user_action_auto_review_preferences` | `userId` key, `enabled`, `skipApprovals`, `createdAt`, `updatedAt` |
| `action_auto_review_preferences` | `id`, `spaceId`, `userId`, unique pair, `enabled`, `skipApprovals`, `createdAt`, `updatedAt` |
| `space_setting_overrides` | key (`spaceId`,`userId`,`setting`); here only `setting = 'confirmations'` |

The database defaults of `enabled` (false) are not the defaults of the product (G1). Nothing is sealed.

## Behaviour

TS: **D** = `packages/db/src/bots/approval-settings.ts`, **R** = `apps/api/src/routes/account.ts`, **C** = `packages/contracts/src/integrations/integrations-rpc.ts`.

| Id | Rule | TS |
|---|---|---|
| S1 | There are two copies of these settings: the account's, and the member's own copy in one space. `scope` in an input (`account` or `space`) names the copy. Without it: the space copy when a `confirmations` override row exists for this member and space, else the account's. | `packages/db/src/spaces/space-settings.ts:40-52`; D:70-76 |
| E1 | `effective`: input `{}`. Answer `{target: {scope, spaceId}, rules, mode}`. Copy, rules and mode come from one repeatable-read snapshot. | R:414-424; D:102-114 |
| L1 | `list`: optional `{scope}`. Rules of the copy, oldest first; equal times by `id`. | R:425-428; D:116-128 |
| L2 | A rule in answers: `id`, `effect`, `matchKind`, `matchValue`, `createdAt` with milliseconds. | R:867-881 |
| W1 | `set` input: `effect` `always_allow`, `require_approval`, `deny`; `matchKind` `tool`, `connector`, `site`, `connection_tool` (**not** `category`, which only exists in old rows); `matchValue` trimmed, at least 1 character; optional `scope`; optional `expectedTarget {scope, spaceId}`. A `connection_tool` value must parse (W2), else the validation answer with `Invalid connection tool`. | C:375-389 |
| W2 | A connection-tool value is `connection-tool:` + JSON `{connectionId ≤128, connectionRevision? integer ≥0, path 1..512 without control or format characters, connectionName 1..160}`. | `packages/contracts/src/integrations/approvals.ts:24-65` |
| W3 | `always_allow` for a `tool` that is approved every time: 400 `BAD_REQUEST` `This tool requires approval each time and cannot be always allowed.` Checked before any lock. | D:177-186 |
| W4 | `matchValue` is stored repaired (no NUL, no lone surrogates: the shared stored-text helper); lock, comparison and row use the repaired text. | D:175-176 |
| W5 | Which copy is written: an `expectedTarget` with a `scope` that differs from a given `scope` → conflict. Then the member row is locked. With `expectedTarget` the copy that applies now must be that scope and that space → else conflict. Without it: S1. Conflict = 409 `CONFLICT`, message `Approval rules changed. Try again.`, data/cause code `APPROVAL_RULES_CHANGED`. | D:78-99 |
| W6 | One rule for one target. Same target = same `matchKind` and same key: a connection tool by `[connectionId, path]`, case kept and the display name ignored; all others by the lower-cased value. Saving removes every other row of the target (other effect, or other spelling) and keeps or creates the row with exactly this effect and spelling. A kept row keeps its `id` and `createdAt`. | D:188-230; `packages/core/src/runs/approval/approval-rule-settings.ts:152-158` |
| W7 | Answer of `set`: the rule as stored. | R:435 |
| W8 | `remove` input: `id`, optional `scope`, `expectedTarget`. Deletes the row of the chosen copy. Nothing deleted: with `expectedTarget` the conflict of W5, without it `{ok:true}`. | D:253-268; R:437-443 |
| W9 | `save_standing(tx, scope, kind, value)` for the approval card: `always_allow` into the copy that applies. For `site` with the value `*`, an existing rule of that target that asks or blocks stays: 409 `Your approval settings ask about every site. Change that rule in settings to allow every site.` | D:193-205, 237-251 |
| G1 | `autoReview/get`: optional `{scope}`. Without a row: `enabled` true, `skipApprovals` false. `mode`: `skipApprovals` → `never`; else `enabled` → `auto`; else `ask`. Answer `{mode, enabled, skipApprovals, checkerAvailable}`. | R:106, 883-896 |
| G2 | `autoReview/set`: `mode`, or `enabled` and `skipApprovals`, each optional; `mode` wins over both (`auto` → enabled, `never` → skip, `ask` → neither). Only given fields change; a first save takes the others from G1. Same choice of copy and same conflict as W5. Answer as `get` with the same `scope`. | R:476-491; D:288-314; C:407-418 |
| G3 | `checkerAvailable`: whether some model can check actions for this member. It comes from `trait ReviewerAvailability { async fn available(&self, actor, scope) -> bool }`. The implementation of this package answers what the server's own configuration gives, else false. The rule is in R:883-974 and needs model roles, credentials and credits: the models plan implements it. | R:883-974 |
| N1 | After each committed write: the `preferences` signal of the account, also when nothing changed. | R:434, 441, 489 |

## Access

Every signed-in member of the space, for their own two copies. Another member's rules are neither listed nor changed, whatever the role; the `id` of another person's rule acts like an unknown one (W8). The table of security events (ACC-1) records `approval.policy.changed` for the writes.

## Transactions and order

Every write is one transaction with read committed:
1. Membership row of this space `FOR UPDATE` (`lock_space_settings`). No row: 401 as for any lost membership.
2. The copy that applies (S1, W5).
3. Rules: advisory lock `approval-rule:account:<user>:<kind>:<key>` or `approval-rule:<space>:<user>:<kind>:<key>`. Mode, account copy only: advisory lock `approval-account:<user>`. Both with `pg_advisory_xact_lock(hashtextextended($1, 0))`, text exactly as given, so that the TS server on the same database waits for it.
4. Read the rows of the kind, delete, upsert.

ACC-23 takes 1, then `approval-account`, then `approval-rule`. Never another order.

`effective` uses `REPEATABLE READ READ ONLY`. The shared `Tenant::begin` locks the membership `FOR SHARE`; for the writes take the stronger lock as first statement instead, not after it.

## Build steps

1. `settings_scope.rs`: `pub enum SettingsScope { Account, Space }`, `pub enum SpaceSetting { Models, Voice, Confirmations, Credentials }` (names as stored, in this order), `pub async fn settings_target(tx, space, user, setting, requested: Option<SettingsScope>)`, `pub async fn lock_space_settings(tx, space, user)`.
2. `approval_rule_value.rs`: the move described above. Check: the tests of `rpc_routines2.rs` stay green unchanged.
3. `approval_settings.rs`: `read_effective`, `list_rules`, `lock_rule`, `lock_account_approvals`, `save_rule(tx, scope, input, requested, expected, keep_stricter)`, `save_standing`, `remove_rule`, `find_preference`, `save_preference`. All writers take `&mut PgConnection`, so that other packages can call them inside their own transaction. Typed error `ApprovalSettingsError::{Changed, AsksEveryTime, AsksAboutEverySite, Storage}`.
4. `rpc_approvals_pg.rs`: the six handlers.

## Acceptance tests

`bins/api/tests/pg_approval_settings_acceptance.rs`:

1. Set a rule, list it after a restart of the router; another member, the same person in another space with an own copy, and a former member do not see it. (S1, L1)
2. `Deny` for `example.test` after `always_allow` for `Example.Test`: one row, the second one. A wildcard-like value `a_b` does not replace `axb`. (W6)
3. Two connection tools that differ only in the letter case of the path: two rules. The same path with another display name: one rule. (W6, W2)
4. `always_allow` for each tool that `tool_allows_standing_approval` refuses: 400 and text; `deny` for it: saved. (W3)
5. `expectedTarget` account while the space has an own copy: 409 with the code; with another `spaceId`: 409; `scope` against `expectedTarget.scope`: 409; nothing written. (W5)
6. Two saves with different effects for one target at once, 20 rounds: one row each time. (W6)
7. An override that starts (ACC-6, or a direct insert under the same member lock) while a save waits: the save lands in the copy that applies after the wait. (W5)
8. Remove of an unknown id, of another person's id: `{ok:true}` and the row stays; with `expectedTarget`: 409. (W8)
9. `save_standing` for `site`/`*` over a blocking rule: refused, rule unchanged; for another site: saved. (W9)
10. Mode: without a row `auto`; `{mode:"never"}` → `never`, both flags; then `{enabled:false}` → still `never` because `skipApprovals` stays; `{mode:"ask"}`. First save with `{skipApprovals:true}` keeps `enabled` true. (G1, G2)
11. `matchKind: "category"`, empty value, a connection value with a control character: validation answer. An old `category` row in the table is listed. (W1, W2, L1)
12. One `preferences` signal for each successful write, none for a refusal. Signed out: 401. (N1)
13. `effective` read while a writer commits rule and mode together: never a mix of the two states. (E1)

## Traps

- `enabled` is false by default in the table but true in the product: an insert must always give both columns.
- Compare targets in Rust after reading the rows, not with `ILIKE`.
- The rule row of another effect must be deleted **before** the insert, in the same transaction; the unique key contains the effect and does not protect you.
- Lower-casing is Unicode lower-casing (`to_lowercase`), as in JavaScript.

## Open points

- `checkerAvailable` may say false although a member's own model could check; the apps then show a hint. It is right once the models plan is in main.
