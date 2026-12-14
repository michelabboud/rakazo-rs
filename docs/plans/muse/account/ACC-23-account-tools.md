# ACC-23 · Bot tools for the account: suggest an approval rule, preferences, feedback

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2 (messages from tools), TOOL-5 (cards), TOOL-36 (policy functions), TOOL-39 (`RunFacts`), ACC-3 (`change_timezone`, `save_patch`), ACC-5 (repository, lock order) |
| Grade | **C** (one tool changes what a bot may do without asking): acceptance tests 1 to 9 exist before the run; deep review |
| Size | 3 tools; about 800 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/approval_rules.rs`, `bins/worker/src/run_tools/preferences.rs`, `bins/worker/src/run_tools/feedback.rs`, `crates/core/src/runs/approval_rule_labels.rs`, `crates/db/src/feedback_reports.rs`, `bins/worker/tests/pg_account_tools.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: three `register` lines · `crates/core/src/runs/mod.rs` (or where `approvals` is declared), `crates/db/src/lib.rs`: module lines |

## Scope

Bot tools `suggest_approval_rule`, `update_preferences`, `feedback`.

Not in it: the gate and the card itself (TOOL-5), `trusted_links` settings, `phone_app_usage` (ACC-16), `user_computer_*` (ACC-24).

## Today in Rust

Only the names, in `crates/contracts/src/bots_builtin.rs` and `crates/core/src/approvals.rs`, and the block `feedback_receipt` in `crates/contracts/src/threads.rs:1064`. Reuse: ACC-5 `read_effective`, `lock_space_settings`, `lock_account_approvals`, `lock_rule`, `list_rules`, `find_preference`, `save_rule`, `remove_rule`; TOOL-36 `url_site`, the mode of P12; `approvals::tool_allows_standing_approval`; `humanize_tool_name` in `crates/adapters/src/tools_executor.rs`; `RunToolContext::begin_thread_write` and TOOL-2 `add_message_in`, `notify_thread`.

## Tables

- The four approval tables and `space_setting_overrides`: ACC-5.
- `user`: the columns of ACC-3. `routines`: through ACC-3.
- `feedback_reports`: `id`, `userId`, `spaceId`, `botId`, `threadId`, `runId`, `kind`, `description`, `createdAt`.

## Behaviour

TS: **Q** = `packages/adapters/src/runs/tools/run-tools-approval-rules.ts`, **F** = `run-tools-feedback.ts`, **U** = `run-tools-preferences.ts` (both beside Q), **D** = `packages/adapters/src/tools/builtin-fleet.tool-definition.ts`, **T** = `packages/adapters/src/runs/tools/run-tool-selection.ts`, **S** = `packages/core/src/runs/approval/approval-rule-settings.ts`.

Names, descriptions and schemas of the three tools word for word from D:486-546. Argument errors: one sentence per problem, joined by a space, `<path>: <message>`, path `input` for the whole object.

**Offering**

| Id | Rule | TS |
|---|---|---|
| O1 | `update_preferences`, `feedback`: only in a run its owner started. `suggest_approval_rule`: also only when the trigger is `user`, `follow_up`, `reaction` or `messaging`. | T:326-329; `packages/core/src/runs/run-state.ts:64-70` |

**`suggest_approval_rule`: before the card** (`prepare`)

| Id | Rule | TS |
|---|---|---|
| R1 | Input: `change` `allow`, `ask`, `block`, `remove`; `tool` 1 to 200 **or** `site` 1 to 2,048, else `input: Name exactly one tool or one site.`; `reason` at most 200; all trimmed; no other key. | Q:42-62 |
| R2 | `allow` → `always_allow`, `ask` → `require_approval`, `block` → `deny`, `remove` → no effect. | Q:42-47 |
| R3 | Tool name: a built-in tool by its name in any case, saved under that name. `ask_user` and `request_takeover`: `<tool> only turns to the user, so approval rules do not apply to it.` | Q:65, 116-123, 187-191 |
| R4 | Else a connected app's tool this run has, by its exact name. Not a batch tool and not a catalog control. Saved as `app-tool/` + JSON `[connectorId, resourceId, toolName]` when the route has a connection and a resource, else by its approval name. Its names: the approval name and all aliases (TOOL-36 `ActionRef`). Unknown: `<tool> is not a tool this bot has. Use the exact tool name; an app action found through the app catalog is set in that app's permissions in Settings.` | Q:124-134, 193; S:89-114 |
| R5 | Site: with `http://` or `https://` the site of the address; else letters, digits, `.`, `-` and an optional port, read as `https://<site>`; saved as `url_site` gives it. Else `<site> is not a web address.` | Q:136-140, 194 |
| R6 | `allow` for a tool that is approved every time (its own flag, or any of its names): `<tool> asks every time, so a rule cannot allow it. Leave it as it is.` | Q:198-212 |
| R7 | Read target, rules and mode in one snapshot (ACC-5 E1). "Shown" rules: same kind, value equal to one of the names in any case. One of them has another value than the one to be saved: `The user's rule for <label> also covers other apps' actions with that name. Tell them to change it in Settings → Approvals.` | Q:142-151, 213-222 |
| R8 | "Now" = the strictest shown rule (`deny`, `require_approval`, then `always_allow`); none = the mode decides. | Q:80-85, 158-163 |
| R9 | Mode never: anything but `block`, or `remove` where "now" is not a block: `This space never asks, so only a block rule takes effect. Tell the user to change the approval mode in Settings → Approvals instead.` | Q:224-230; S:15-21 |
| R10 | `remove` without a shown rule, or the wished effect is "now" and exactly one rule is shown: `Nothing to change for <label>: <now text>. Tell the user it is already set that way.` | Q:87-92, 231-234 |
| R11 | Looser than now (order: block, ask, no rule, allow; `remove` counts as no rule) while the run is tainted: the text of Q:239, word for word. Stricter is allowed. | Q:235-240 |
| R12 | Every refusal of R1 to R11 has the code `approval_rule_suggestion_refused`, writes nothing and shows no card. | `run-tool-request.ts:627-633` (beside Q) |
| R13 | Stored request: `{change, matchKind, matchValue, names, shown: [{matchValue, effect}] sorted by matchValue, target}`. It is `effect_request`, and it is what runs. | Q:242-243; `run-tool-request.ts:784-793` |

**The card**

| Id | Rule | TS |
|---|---|---|
| K1 | Title `Always allow “<label>”?`, `Always ask before “<label>”?`, `Block “<label>”?`, `Remove your rule for “<label>”?`. The label's characters of `CARD_TITLE_ESCAPED_CHARACTERS` get a backslash. Label: the site itself; a tool as S:117-134. | Q:104-110; `packages/core/src/runs/action-approval.ts:919` |
| K2 | Lines in this order: `Now: <text>`; `Applies to: …` (two texts, by target); for a site the sentence of Q:95-102; `Why: <reason>` (redacted, white space joined) when given; `You can change it later in Settings → Approvals.` | Q:244-255 |
| K3 | It waits for the person in **every** mode, also "never" (TOOL-5 T5-13), and is asked every time: answers `Apply now` and `Deny`, no "always". | `packages/adapters/src/approvals/approval-ask.ts:137-150`; `run-tool-gate.ts:448-451` |

**After "Apply now"**

| Id | Rule | TS |
|---|---|---|
| A1 | Runs only from an approved effect with a request of the form R13, never in a helper: else `Approval rules change only after the user approves the card.` | Q:271-275 |
| A2 | One transaction: `lock_space_settings`; for the account copy `lock_account_approvals`; `lock_rule`. Then read again. | Q:279-285 |
| A3 | The rules shown now differ from the stored `shown`, or the target no longer applies, or the mode is never and R9 would refuse → nothing is written: `The user's approval settings changed after the card was shown. Nothing was saved.` | Q:285-308 |
| A4 | Save: ACC-5 `save_rule` with `expected = target`. Remove: every shown rule by id, with `expected`. After the commit: the rules the gate holds for this run are dropped, the signal `preferences` of the account, answer `{saved: true, change}`. | Q:297-311 |
| A5 | In a continuation the model sees the call as `{change, tool or site: matchValue}`, not the stored form. | Q:259-268; `packages/adapters/src/runs/assembly/run-assembly-context.ts:401` |

**`update_preferences`**

| Id | Rule | TS |
|---|---|---|
| P1 | Not started by the owner: `Account preferences change only in a chat the user started.` | U:20-21 |
| P2 | Fields, all optional: the chat preferences of `ChatPreferencesPatchSchema`, `timezone` (a known IANA zone), `marketingEmails`. Unknown keys: `Unsupported account preferences: a, b.` | U:13-32 |
| P3 | No field: only read. A change from a helper: `Helpers cannot change account preferences.` | U:33-37 |
| P4 | `marketingEmails` false → `marketingEmailOptOutAt` now; true → null. With `timezone`: ACC-3 `change_timezone`, all fields in its one transaction, so the routines move with it. Without: ACC-3 `save_patch`. | U:43-62 |
| P5 | Signal `preferences` only when a chat preference was given. | U:63-67 |
| P6 | Answer: `timezone`, `marketingEmails` (true when there is no opt-out), and the chat preferences, null where nothing is set. | U:68-72 |
| P7 | `settings_change` is set: in a run that read outside text the review looks at it. | `run-tool-request.ts:626`, 105-106 |

**`feedback`**

| Id | Rule | TS |
|---|---|---|
| F1 | `kind` `bug` or `feedback`; `description` trimmed, 1 to 2,000; no other key. | F:10-15; `packages/contracts/src/bots/builtin-tools.ts:18-20` |
| F2 | 5 reports of this person in the last hour, over all bots and spaces: `Too many reports in the last hour. Try again later.` | F:17-34 |
| F3 | One transaction: the row, with the run's secrets removed from the text; then, unless the trigger is `tickets`, a bot message with the block `{kind:"feedback_receipt", reportId, reportKind, description}` (text as stored). In a `bot_message` run the message does not mark the chat unread; it never counts as the answer of the run. | F:36-69; `run-state.ts:48-62` |
| F4 | After the commit: `notify_thread`. Answer `{sent: true, id}`. | F:71-80 |

## Access

Every tool acts for the run's person only, in their account or their copy for this space. `suggest_approval_rule` writes nothing without that person's answer to the card; TOOL-5 already refuses an answer from anybody else. No tool reaches another member's rules.

## Transactions and order

A2 is ACC-5's order, never another. `feedback` uses `begin_thread_write`, so the lease is checked with the insert. The count of F2 is read inside that transaction (the TypeScript code reads it before; two reports at once may both pass there).

## Build steps

1. `approval_rule_labels.rs`: `rule_label`, `card_title`, `current_effect`, `looser_than`, as pure functions over strings.
2. `approval_rules.rs`: `Suggestion::parse`, `prepare`, `apply`. R4 needs the run's loaded app tools with route, batch flag and approval flag. If `RunToolContext` has no view of them yet, handle built-in tools and sites, answer R4's "unknown" text for the rest, and write it in the report.
3. `preferences.rs`. 4. `feedback_reports.rs`, `feedback.rs`.

## Acceptance tests (`bins/worker/tests/pg_account_tools.rs`)

1. Mode never, ask, auto: the suggestion always shows a card; nothing is in the tables before the answer. Deny: still nothing. (K3, A1)
2. Apply: exactly the stored request is written, also when the continuation calls the tool with other arguments. (R13, A1)
3. Between card and answer: the rule changed, the space got its own copy, the mode became never: three times A3's text and unchanged tables. (A3)
4. Tainted run: `allow`, and `remove` of a block or ask: refused; `ask` and `block`: card. (R11)
5. `allow` for each tool that is approved every time: refused; `block`: card. (R6)
6. Two cards for one target answered at once: one rule, one A3. (A2)
7. Account copy and space copy: the "Applies to" text and the written table. (K2, A4)
8. All texts of R1 to R10 literally, with title and lines for a name with `*` and `[`. (K1, K2)
9. After `allow` the same run does not ask again for that tool. (A4)
10. Preferences: read; timezone with another field in one save, a routine moved; unknown key; helper; a run by a routine does not have the tool. (O1, P1-P6)
11. Feedback: five and the sixth; a secret of the run in the text is not in row, message and answer; `tickets` run: row without message; lease lost: neither. (F2, F3)
12. The cases of `run-tools-feedback.test.ts` and `run-tools-preferences.test.ts`.

## Traps

- `shown` compares value **and** effect after sorting; the order of the rows in the table must not matter.
- R10's second half needs "exactly one rule shown": two rules of one target are cleaned up by saving again.
- A label goes into a title with Markdown: escape once, not in the lines.

## Open points

- None.
