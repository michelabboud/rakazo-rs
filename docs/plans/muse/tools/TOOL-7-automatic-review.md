# TOOL-7 · A model checks a call in place of the owner

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-3 (`ModelCall`), TOOL-5, ACC-5 (its trait `ReviewerAvailability` is implemented here), MOD-19 (model of the role `approval`); models area: effective approval model, key of a chosen model, model call charges (BIL-3) |
| Grade | C. Before the run Ari or Opus writes `bins/worker/tests/pg_auto_review.rs`. Deep review after the run. |
| Size | no procedure · about 1,450 new lines, of which 350 are prompt text |
| Files you may create or edit | new: `crates/core/src/auto_review/{mod,prompt,args,targets,verdict,command_cut}.rs`, `crates/adapters/src/decision_models.rs`, `bins/worker/src/run_tools/gate/review/{mod,request,candidates,llm,decision}.rs`; edit: `bins/worker/src/run_tools/gate/mod.rs` (install the reviewer), `bins/api/src/rpc_approvals_pg.rs` (the `ReviewerAvailability` of ACC-5) |
| Shared lines | `crates/core/src/lib.rs`, `crates/adapters/src/lib.rs`: module lines |

## Scope

`CallReviewer` of TOOL-5: which model checks, what it is told, how its answer is read, backups, storing the verdict. Two kinds: an ordinary model that answers in JSON, and a decision model behind one HTTP protocol.

Not here: choosing the models in the settings (models area), the decision itself (TOOL-36).

## Today in Rust

Nothing. The `autoReview` procedures only store the mode.

## Tables

`external_effects.reviewDecision`, `reviewReason`, `reviewModel`. Usage rows through the models and billing areas, with the operation id `auto-review:{run}:{effect}`.

## Behaviour

Paths below `packages/adapters/src/`; `ar` = `approvals/auto-review.ts`.

| Id | Rule | TS |
|---|---|---|
| T7-1 | Runs only when the plan is Judge. A reused row with a verdict is not reviewed again: pass → allow; ask or error → ask. A row without one is reviewed. | `runs/tools/run-tool-gate.ts:657-703` |
| T7-2 | Order of checkers: the member's chosen model, or the deployment's; the member's backups; the included checker of the deployment when credits are on and it is not the first already. Equal entries are skipped. | `runs/tools/run-tool-review.ts:153-188`; `approvals/auto-review-backups.ts:11-35` |
| T7-3 | Only an error moves to the next one. An ask is final. When the included checker fails too, the reason of the owner's own choice is kept. | `auto-review-backups.ts:35-58` |
| T7-4 | Deployment checker from the environment: `RAKAZO_AUTO_REVIEW_PROVIDER`, `RAKAZO_AUTO_REVIEW_MODEL`, then local models, then the deployment's model. `scripted` only with the scripted runtime. Configured: rules at 182–206. | `ar:92-206` |
| T7-5 | A chosen model without a connection and without credits → error `Checker connection is unavailable.` Failure texts by class. Only the class is logged. | `approvals/auto-review-failures.ts:36-82`; `runs/turn/run-auto-review.ts:108-152` |
| T7-6 | Time limit: `RAKAZO_AUTO_REVIEW_TIMEOUT_MS`, 200 to 30,000, otherwise 10,000 ms. | `ar:55-61` |
| T7-7 | Arguments over 8,000 characters of JSON → ask, `Too long to review.` Not for a new site. | `ar:385-398` |
| T7-8 | Whose words are the task: normally the task prompt; for a follow-up or chat-app run the owner's words; for helpers the owner's words at the origin (empty → ask); for a webhook the owner's routines (empty → ask). Only the owner's words for a new site, an own-computer action, and lasting writes, except in runs started by `created` and `call_end`. | `run-tool-review.ts:60-88, 107-121` |
| T7-9 | Arguments: names like password, secret, token, key, authorization, cookie, credential → `[redacted]`, at every depth; known secret values redacted in names and values. | `ar:208-254` |
| T7-10 | Own computer: `browser_act` shows the origin of the page the browser reported and drops a page the model wrote. A shell command over 6,000 characters is cut to start and end, with the addresses of the part left out; more than 20 addresses → no cut. | `ar:256-383` |
| T7-11 | Long text changes (`update_bot` instructions, routine prompt) are shown as changed lines when that is shorter. | `approvals/changed-text-review-args.ts:15-68`; `runs/tools/run-review-context.ts:42-81` |
| T7-12 | The owner's last 3 messages before the starting one, within 2 hours, 300 characters each; none at all when one of them cannot be read whole. | `approvals/review-owner-messages.ts:4-19`; `runs/assembly/run-trust.ts:222-279` |
| T7-13 | Targets named only by outside text: addresses, hosts and payees in the arguments that stand in the outside text of this run (last 400,000 characters) and not in the owner's words; at most 10. Not for a new site or a memory save. | `approvals/review-target-sources.ts:12-179`; `run-review-context.ts:14-40` |
| T7-14 | Prompt text verbatim from `approvals/auto-review.prompt.ts` (instructions, question per kind, rubric per lasting write). Version label `approval-v11`. | `auto-review.prompt.ts:7-333`; `decision-auto-review.ts:27` |
| T7-15 | Reading the JSON answer: the whole reply is one object, optionally in one code fence, with no repeated top-level key. Anything else that still reads as a verdict → ask. Unreadable → error, with one more try. | `ar:410-471, 590-597` |
| T7-16 | An error reply of the runtime (`I hit a problem:`, `Unknown model `) → error `Checker returned no decision.` | `ar:473-589` |
| T7-17 | Reason: one line, dashes normalized, at most 160 characters. | `ar:400-408` |
| T7-18 | Decision models: protocol, hosts, schema, body limit 64,000 bytes, no redirects, error classes by status; the catalog of models from the spec files. Pass only with confidence at or above the floor: the configured one, else from the calibration. A confidence below → ask without a reason. An unreadable configured floor is a start-up error. | `approvals/http-decisions.ts:22-211`; `approvals/decision-auto-review.ts:48-117`; `approvals/decision-models.ts:8-47`; `ar:73-80`; `approvals/decision-specs.ts:9-27` |
| T7-18a | The older setting with the provider name `jev` is the same decision model with the host `typesafe`, its calibration, and the default model name; no key → set-up error. No second implementation. | `providers/decision/typesafe/jev-auto-review.ts:1-25`; `providers/decision/typesafe/decision-model.ts:1-12` |
| T7-19 | Verdict to decision with TOOL-36 P11. Store decision, reason, model on the row; audit `approval.auto_reviewed`, actor system with the model as label. | `run-tool-review.ts:189-243` |
| T7-20 | A trouble around the checker (key, refresh) counts as an error verdict with `Checker could not authenticate.`, never as a failed run. An aborted run writes nothing. | `run-tool-review.ts:206-226` |
| T7-21 | Each check is a model call with its own usage; funded by the operator for the included checker, by the customer otherwise. | `runs/turn/run-auto-review.ts:52-107` |
| T7-22 | `ReviewerAvailability`: the cited function, with the models area's reads. | `apps/api/src/routes/account.ts:883-975` |

## Access

Runs with the run's user and their connections. The checker receives no tool result and no inbound message, only what T7-8 to T7-13 name.

## Transactions and order

No transaction is open during a model call. The verdict is written with the lease check; a lost lease writes nothing.

## Build steps

1. `prompt.rs` as text constants; compare byte for byte with the TS output for the request fixtures. 2. `args`, `command_cut`, `targets`, `verdict`. 3. Candidates. 4. Ordinary model. 5. Decision model. 6. Install, `ReviewerAvailability`.

## Acceptance tests

Port the cases of `auto-review.test.ts`, `auto-review-backups.test.ts`, `review-target-sources.test.ts`, `decision-auto-review.test.ts`, `http-decisions.test.ts`, `changed-text-review-args.test.ts`. With the database:

1. pass → the call runs without a card, the row has the verdict, audit exists.
2. ask → card with the reason. 3. error of all checkers → card for a consequential call, allow for a review-only connector read per P11.
4. Restart after the verdict: no second model call. 5. Abort during the check: no verdict.
6. Webhook and helper run without owner's words: card, no model call.
7. A secret in the arguments does not reach the request body.
8. A new site passed by the check: the second address of that site is checked again (T5-29).
9. First checker without a connection, backup passes. 10. Usage has one operation id per effect.

## Traps

- Cutting arguments hides actions. Only the shell command is cut, and only with its addresses listed.
- Reading a verdict with a tolerant JSON parser turns prose into an approval.

## Open points

- `approvals/auto-review.prompt.ts` is copied as text; its licence is the project's own. Compare with the live TS commit before the run.
