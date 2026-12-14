# TOOL-5 · Asking the owner before a tool acts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2, ACC-5 (`rakazo_db::approval_settings`), TOOL-10, TOOL-11, TOOL-36 |
| Grade | C. Before the run Ari or Opus writes `bins/worker/tests/pg_approval_gate.rs` and `crates/db/tests/pg_approval_answers.rs` with the cases below. Deep review after the run. |
| Size | 1 job, 1 gate, 1 answer branch · about 1,500 new lines |
| Files you may create or edit | new: `bins/worker/src/run_tools/gate/{mod,facts,trust,decide,card,card_text,draft,replay}.rs`, `bins/worker/src/jobs/approval_expire.rs`, `crates/db/src/approval_answers.rs`; edit: `bins/worker/src/run_tools/{execute,mod}.rs` (install the gate), `bins/api/src/rpc_thread_answers_pg.rs` (register the branch) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod approval_answers;` · worker job registration: `approval.expire` |

## Scope

The real `CallGate`: what a call is (facts), what the run has been given (trust), the decision, the approval card, the pause, the owner's answer, running the approved call after the pause, and the end of a card nobody answers.

Not here: rule resolution and the plan (TOOL-36, use it), reading and saving rules (ACC-5), the review by a model (TOOL-7; until it is in main `Judge` is treated as `Ask`), what one tool's card says beyond the generic form (the tool's own `prepare` gives `card`).

## Today in Rust

- TOOL-1 calls `CallGate::decide` after the effect row is recorded; `NoPersonGate` refuses. Replace it here. `PreparedCall` carries `held_for_approval`, `mandatory`, `settings_change`, `ignores_allow_rules`, `card`, `effect_request`, `route`.
- `rakazo_core::approvals`: `unattended_approval_expire_after_ms_from_env`, `approval_card_expires`, `is_owner_started_run`.
- `pause_run_in` and `CardBranch` from TOOL-11. `external_effects::{claim_in, decide_in, denied_requests}` from TOOL-1.

## Contract

```rust
pub struct PersonGate { pub reviewer: Option<Arc<dyn CallReviewer>>, /* … */ }          // implements CallGate
#[async_trait] pub trait CallReviewer: Send + Sync {                                     // TOOL-7
    async fn configured(&self, ctx: &RunToolContext) -> bool;
    async fn review(&self, ctx: &RunToolContext, call: &ReviewCall) -> Option<Verdict>; // None: run aborted
}
pub struct RunTrust { /* owner words, trusted sites, trusted connections, rules, mode */ }
impl RunTrust { pub async fn owner_words(&self) -> …; pub async fn sites(&self) -> …;
    pub async fn tainted(&self) -> …; pub fn forget_rules(&self); }                      // ctx.trust()
```

`RunTrust` is public: MEM-25 (routines), TOOL-19 (page browser), PAG-13 (web) read it.

## Tables

`external_effects` (`status`, `request`, `batchActions`, `review*`, `result`), `action_approval_rules`, `user_action_approval_rules` (through ACC-5), `messages` (card), `runs`, `steering_messages`, `attempts`, `rakazo_jobs`.

## Behaviour — facts and trust

`gate` = `packages/adapters/src/runs/tools/run-tool-gate.ts`, `trust` = `packages/adapters/src/runs/assembly/run-trust.ts`, `core` = `packages/core/src/runs/action-approval.ts`.

| Id | Rule | TS |
|---|---|---|
| T5-1 | Built-in or connector call. Connector: name, aliases, kind and declared read-only from `route`. A batch is judged by each action in it; an entry without a name must ask. With an approval scope every action is resolved to the connection first; when that fails → refuse `connector_actions_unresolved`, text at the cited line. | `gate:157-211` |
| T5-2 | `attach_file` with `screenshot: true` is also judged as `computer_observe`. | `gate:188-191` |
| T5-3 | Search and load of a connector catalog, and a tool-discovery read that is not declared a write, need no decision. | `gate:194-209` |
| T5-4 | A call that sends to a site (`web_fetch`, `paid_request` with a url, a routine that watches an address): the address is normalized and the normalized form is used for card, effect and call. Not http(s) → `fetch_url_invalid`, `"url must be an http(s) URL"`. Longer than 2,048 → `fetch_url_too_long`, `"url must be at most 2048 characters"`. | `gate:212-234`; `approvals/approval-ask.ts:31` |
| T5-5 | The site is "given" when the exact address came from a search result of this run, is one of the product's own help pages (`web_fetch` only), is in the trusted sites, or has an always-allow site rule. Otherwise it is a new destination. | `gate:241-252`; `core:508-545` |
| T5-6 | Trusted sites of a run: sites in the owner's words; plus the sites of `web_fetch` and `paid_request` effects of this run that passed, except those passed by the review. | `trust:280-303` |
| T5-7 | Owner's words: the owner's own message that started the run (app or own chat app); a routine's instructions as saved at the start; for a webhook the prompts of the owner's routines; for helpers the owner's message at the origin; plus what the owner typed into this run's question cards. Never text of a bot, a channel member, a webhook delivery or a tool. | `trust:144-221` |
| T5-8 | Tainted: the state from TOOL-1, or the run has more than one attempt, or it took in a message that another trigger or a channel brought. | `packages/adapters/src/runs/assembly/run-context.ts:491-509`; `trust:347-362` |
| T5-9 | A connector read asks after taint when its connection was not used by a passed effect before. Key of a connection: `resource:{connector}:{resource}` or `kind:{kind}`; for a batch one key per app. | `trust:37-72, 311-346`; `gate:255-278` |
| T5-10 | Routine changes after taint, routines that name a new site or add events, watches that run a command or repeat a request: the flags exactly as in the cited lines. The predicates of the routine package are called, not rewritten. | `gate:279-309, 356-381` |
| T5-11 | Actions on the own computer after taint are review-only; only in mode auto is this looked up. | `gate:310-352` |
| T5-12 | Consequential, mandatory, ignore-allow, "asks every time": as in the cited lines. `mandatory` of `PreparedCall` counts as `paying`. | `gate:353-383` |

## Behaviour — decision, card, answer

| Id | Rule | TS |
|---|---|---|
| T5-13 | Rules resolve with `resolve_for_tools`; a batch with an unnamed entry never ends as allow; with `ignores_allow_rules` an always-allow counts as no rule. Then `plan_action_gate`. `suggest_approval_rule` is planned in mode ask when the space never asks. | `gate:384-463` |
| T5-14 | Deny: audit `denied` with reason `rule` or `never_asks`; code `approval_denied`; the three texts at the cited lines, with the names of the deciding rules. No effect row is written for a denied call: so the plan is made **before** recording. Move the gate's `plan` step before T1-11 and keep `decide` after it. | `gate:464-478, 818-829` |
| T5-15 | The effect key of a call that needs a decision uses the base key for the first occurrence. `request_secret` without a code and `connect_app` always use it. | `gate:522-551` |
| T5-16 | Repeat of a denied action of the same tool in this run: the new row becomes `denied` with `{"refused":"repeat"}`; code `action_denied_repeat`, text `DENIED`. Rows with a result (refused, expired) are not counted. Not checked for `web_fetch`, `secret_request`, `request_secret`, `connect_app`. Page work compares only within the same purchase site. | `gate:605-644`; `core:221-244` |
| T5-17 | An existing row is handled as in T1-12; for an `intended` row with a run that already waits, the turn pauses again and no second card is posted. | `gate:732-802` |
| T5-18 | Several calls of one response need approval: the first shows its card; the others return the pause result and are asked after the resume. | `gate:904-913` |
| T5-19 | Card order: renew the lease (lost → stop without a card), publish the narration above it, flush the workspace, save the turn, settle running helpers, then pause with the card. In the same transaction: the job that forgets run secrets, and T5-25. Failure to pause after a good renewal is an error of the run: `"Could not pause this run for approval; try sending again."` | `gate:915-973` |
| T5-20 | After commit: start the follow-up run of steering messages, report the wait to a bot that waits for this run, push notice `"{bot} needs approval"` with the action's name as body and nothing of its arguments. | `gate:961-972` |
| T5-21 | Card: `kind ask`, `approvalEffectId`, text, detail, `status pending`, actions allow, always, deny. "Always" is left out when the tool asks every time or the card is once-only. Titles, details, limits (500, 4,000), batch lists, site cards with "every site", outgoing drafts, receipts: port the cited functions. Every text passes the redaction of T1-23. | `approvals/approval-ask.ts:24-693` |
| T5-22 | Answer branch (`CardBranch`): answers allow, always, always_any_site (only when the card offers it), deny; a draft answer carries edited values; an instruction card accepts `{"instructions": "…"}` up to the limit and nothing else. An answer the card does not offer → `None`. The effect must be `intended` and of this run. | `packages/db/src/threads/thread-ask.ts:327-376` |
| T5-23 | Always: only the run's user. A site call saves a site rule; a batch saves one rule per action that allows it; connection tools only while the connection's revision is the same (shared servers: row locked for share). When nothing can be saved, the answer is recorded as `allow`. Saving happens in the same transaction through ACC-5 `approval_settings::save_standing`. | `thread-ask.ts:376-398, 506-523`; `packages/db/src/bots/approval-settings.ts:39-65, 237-251` |
| T5-24 | Effect: `intended` → `approved` or `denied`; no row changed → 409 `"This request was already answered."` and nothing of the answer stays. Edited instructions also get a new key. After commit the audit `approval.decided` with `{decision, effectKind, effectId, runId}`. | `thread-ask.ts:467-505, 650-663` |
| T5-25 | Unattended runs (routine, webhook, bot_message, spawn, tickets): a job `approval.expire {runId, effectId}` is put in with the pause, due after 30 minutes or the configured time (1 minute to 30 days). It answers `deny` with `expired`, the row gets the result text, the run is woken. An answered card or a run that no longer waits: nothing. | `approvals/approval-expiry.ts:12-63`; `thread-ask.ts:162-166, 496-501`; `core:276-308` |
| T5-26 | After the resume the approved rows of the run are replayed in order `createdAt, id`. The next call must be that tool, with the stored request, not the arguments of the model. Another call first → code `approved_request_not_replayed`, `"Approved request {a} must be replayed before {b}."` With a saved turn the paused call is run again directly. | `runs/tools/run-tool-request.ts:247-365`; `approvals/approval-effect.ts:53-98` |
| T5-27 | Without a readable saved turn the model is told in text which approved requests to call. If it ends without calling them, the run fails with `APPROVED_ACTION_NOT_RUN_ERROR`. | `lifecycle/run-effects.ts:64-151`; `approval-effect.ts:76-88` |
| T5-28 | A connector request is stored with its route (connector, resource, revision, connection, tool). On replay the live route must match; a changed connection → `connector_connection_changed` and nothing runs. The helpers for the stored forms are ported from `approval-effect.ts`. | `run-tool-request.ts:185-246, 265-306`; `gate:588-603` |
| T5-29 | Past the gate: a new site passed by a person or rule becomes trusted for this run; one passed by the review does not. Connections of a connector call become trusted. | `gate:806-814` |

## Access

Only the run's user answers (TOOL-11). Rules are read for the run's user and the space's effective copy. A card in a shared chat shows the action to its readers; it never shows a secret value.

## Transactions and order

- Plan (reads only) → record → decide → card. The pause and its card are one transaction; the saved turn is written before it.
- Answer: membership (update, because rules may be written) → thread → copy → run → effect → rules → message. ACC-5 takes the membership row first (`lock_space_settings`): the answer handler must take it at the start, or two answers can block each other.
- The job and the person can answer at the same moment: the claim `waiting_input → queued` decides.

## Build steps

1. `trust.rs` (T5-6 to T5-9). 2. `facts.rs` (T5-1 to T5-5, T5-10 to T5-12). 3. `decide.rs` with the plan step moved. 4. `card_text.rs`, `draft.rs`, `card.rs`. 5. `approval_answers.rs`. 6. `replay.rs`. 7. The job. 8. Install the gate.

## Acceptance tests

1. Mode ask, a tool that needs approval: card, run waits, handler not called; allow → the call runs once with the stored arguments; deny → text `DENIED`, the run goes on.
2. Always: rule saved, the next call in the same and in a later run does not ask. A tool that asks every time offers no "always"; a forged `always` is refused.
3. Never: runs without a card; a deny rule still refuses; a steerable call is refused with its text.
4. Two calls need approval at once: one card, the second asks after the first.
5. Worker stops after the pause, before the answer, after the claim: the action runs at most once.
6. Two answers, answer and expiry, answer and stop, at the same time: one outcome.
7. Expiry: 30 minutes by default, configured value, value out of range; no expiry for a chat with a person.
8. After expiry a later call of the same tool may ask again; after a denial it is refused.
9. Another member answers; the owner of the space who is not the run's user answers: refused.
10. Sites: named by the owner, by a search result (exact address only), by a page the run read; always for one site; every site.
11. Taint: first connector read free, after outside text it asks; a second attempt counts as tainted.
12. Batch: one blocked action refuses all; one allowed action does not allow the others; an unnamed entry asks.
13. Connection changed between card and answer: not run.
14. Edited draft and edited instructions: exactly the edited values are used; a longer text is refused.
15. Card, push notice, event and log contain no secret value and the notice no argument.
16. No effect row for a denied call.
17. A run paused by TypeScript with an open card is answered and resumed in Rust.

## Traps

- The model may resume with other arguments than the approved ones. The stored request wins.
- `result = null` separates a denial by a person from a refusal by the system.
- `jsonb` sorts keys; compare requests by the digest of T1-9, not by text.

## Open points

- The questions for a page purchase, a saved card and a saved login need the page browser (TOOL-19); they come through `PreparedCall.mandatory` and `card`.
