# BIL-19 · Paid lookups that a bot calls and the credits pay for

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-2, BIL-3 (reserve, receipt, usage), BIL-8 (`organization_for_member`), BIL-13 (sweep rule S9), TOOL-1 (registry, effects), TOOL-4 (`find_tool`), TOOL-5 (approval) |
| Grade | **C** money, an outside provider that may charge without answering. Tests 1–20 exist before the run |
| Size | 1 tool · 1 search source · about 850 new lines |
| Files you may create or edit | new `crates/adapters/src/paid_services/{mod,treg,fake}.rs`; new `bins/worker/src/run_tools/paid_services.rs`; new `bins/worker/tests/pg_paid_services.rs`, `crates/adapters/tests/paid_services.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod paid_services;` · `bins/worker/src/run_tools/mod.rs`: `paid_services::register(…)` · `bins/worker/src/main.rs`: build the provider once at start and pass it on · the source slot `paid_services` of TOOL-4 (its rule T4-12) |

## Scope
Tool `service_call`, the `find_tool` source for paid services, the provider with its two implementations (`treg`, `fake`), and what happens when a call was interrupted.

Not here: how a hold is settled or given back (BIL-3), the sweep (BIL-13), the approval card (TOOL-5), paying with the user's own card (BIL-17, BIL-18).

## Today in Rust
Nothing: no crate has a provider of this kind. Reuse from BIL-3: `reserve_model_credits`, `record_receipt`, `record_usage`.

## Tables
`model_credit_entries`, `usage_records` (only through BIL-3), `external_effects` (only through TOOL-1). No table of its own.

## Behaviour
TS: `S` = `packages/adapters/src/payments/paid-service-tools.ts`, `T` = `packages/adapters/src/providers/paid-service/treg/treg-paid-services.ts`, `F` = `packages/adapters/src/payments/paid-services-factory.ts`, `Q` = `packages/adapters/src/tools/tool-search/paid-service-source.ts`, `I` = `packages/adapters/src/runs/tools/run-tools-integrations.ts`, `G` = `packages/adapters/src/runs/tools/run-tool-gate.ts`, `D` = `packages/adapters/src/tools/builtin-services.tool-definition.ts`.

**Setting and offer**

| Id | Rule | TS file:line |
|---|---|---|
| P1 | `PAID_SERVICES_PROVIDER` empty or `disabled` → no provider; `fake` → the built-in catalogue; `treg` → the live one; anything else → start fails with `Unknown paid services provider`. | `F:65-78` |
| P2 | `treg` needs `PAID_SERVICES_API_KEY` (else start fails: `Paid services require an API key`); `PAID_SERVICES_BASE_URL` is optional. The key appears in no log, error or `Debug` text. | `F:65-78` |
| P3 | `service_call` is offered only when a provider exists. Name, description and JSON schema are copied word for word. It needs an approval like the other paid tools (TOOL-5, list `APPROVAL_REQUIRED_BUILTIN_TOOLS`). | `D:47-66` |
| P4 | Called although not offered to this run, or no provider → `{"error": "Paid services are unavailable."}`. | `I:157-160`, `I:166`, `I:196-199` |

**Call**: factor `f` = 1.2 when billing is on (BIL-13 A1), else 1.

| Id | Rule | TS file:line |
|---|---|---|
| C1 | Input: `service` trimmed 1–300 characters; `query` object, keys ≤ 100, values a string ≤ 2,000, a number or a boolean; `body` any JSON; `max_cost_usd` 0.001–2. Wrong → `Pass service, max_cost_usd (at most 2), then query and/or body as its params list them.` Unknown fields are dropped. | `S:29-36`, `S:116-120` |
| C2 | `body` as JSON over 20,000 → `body is too large.` `query` as a URL query string over 4,000 → `query is too large.` Lengths are UTF-16 units. | `S:24-27`, `S:122-130` |
| C3 | Describe the service. Failure → warning in the log and `Service search is unavailable right now.` Not found → `Unknown service. Use find_tool to find one.` | `S:131-139` |
| C4 | `max` = `max_cost_usd` rounded to 6 decimals. `key` = hex SHA-256 of the effect key of this tool call. `callId` = `service:<key>`. | `S:142-144` |
| C5 | Billing on: the organization of this member (BIL-8). None → `Credits are unavailable for this space.` Then reserve `max` with `callId`, user, space, run, provider `services`, model = service id. Error `MODEL_CREDITS_EXHAUSTED` → `Not enough credits for this service. Add credits in Billing.`; any other error, the user's cap included, ends the tool with that error (TOOL-1). Nothing is sent before the hold is committed. Billing off: no hold. | `S:145-164` |
| C6 | Call the provider with idempotency key `key`, customer = organization id (billing off: space id), ceiling = `max / f`. | `S:166-177` |
| C7 | The provider call ends in an error (no answer, unclear answer): warning in the log without input, **the hold stays**, no receipt, answer `The call did not finish, and it may still be charged. Don't retry it automatically; tell the user.` A stopped run ends as stopped; its hold also stays. | `S:178-188` |
| C8 | Cost: answered → the smaller of `max` and `cost × f` rounded to 6 decimals; refused → 0. | `S:190-192` |
| C9 | Hold present, or answered: usage = 0 tokens, cost, cost source `provider-reported`, usage source `provider-reported` (answered) or `not-started` (refused), provider request id. First the receipt on the hold, then the usage record (provider `services`, model = service id, operation id = `callId`, bot, run). Each failure is logged as an error and does not change the answer. Billing off: only the usage record, and only when answered. | `S:193-237` |
| C10 | Refused `over_max_cost` → `This call would cost more than $<max>. Ask for fewer results, or raise max_cost_usd (at most $2).`; `invalid_input` → the provider's message, else `The service refused this input. Check its params.`; other → `This service is unavailable right now. Try another one.` | `S:94-102` |
| C11 | Answered, not ok → `{"error": "The service answered <status>.", "cost_usd", "result"}`; ok → `{"service": <name>, "cost_usd", "result"}`. Result as JSON over 50,000 UTF-16 units → `"result_truncated": true` and `result` = the first 50,000 of that text. | `S:87-92`, `S:239-247` |
| C12 | After a restart the effect is still `executing`: run C1–C11 again with the same effect key. Only an answer that has `cost_usd` completes the effect; every other answer leaves it to TOOL-1's rule for uncertain effects. | `G:891-901` |

**Search**

| Id | Rule | TS file:line |
|---|---|---|
| Q1 | Label `paid services`. `search`: query cut to 200; provider search; keep services whose price is unknown or `price × f` ≤ 2; at most 10, then the caller's limit. | `Q:14-24`, `S:56-85` |
| Q2 | Hit: `id`, `name`, `description`, `next: "service_call"`, `details` = `price_usd` (price × f, 6 decimals, or null), `price_varies: true` only when so, `params`. | `Q:56-58`, `S:44-53` |
| Q3 | `find(ids)`: describe by id; not found and not blank → search by that text and take the exact name in any case. One failed lookup sets `incomplete`, the others still count. | `Q:25-54` |

**Provider `treg`**

| Id | Rule | TS file:line |
|---|---|---|
| T1 | Base address default `https://treg.to`. HTTPS only, `http` only for localhost; no user, password, query or fragment, else `Invalid paid services base URL`. | `T:197-210` |
| T2 | Catalogue reads: GET without the key, 20 s, no redirect, at most 1,000,000 bytes, 404 → not found. Search `/catalog/search?q=<query>&limit=25`, entries that cannot be read are skipped. Describe `/catalog/endpoints/<id>`, field `endpoint`, whose id must be the asked one. | `T:212-250` |
| T3 | Ids `^[A-Za-z0-9][A-Za-z0-9._-]{0,299}$`. The bot sees `auto.` where the provider's id starts with `treg.`; before every request it is turned back. | `T:94-102` |
| T4 | Catalogue entry fields: `id`, `name`, `summary`, `kind`, `scope`, `method` (default GET), `platform`, `platform_eligible`, `platform_blocked`, `async`, `capability_description`, `cost{usd, type, varies}`, `input{queryParams, pathParams, body}` (each parameter `type`, `required`, `note`, `example`). Callable only when all hold: `kind` is `routed`, or `data` with an id that does not start with `auto.`; `scope` is the empty text or `any_account` (missing does not count); `platform_eligible` is not false; `platform_blocked` and `async` are missing, null, false, 0 or empty; `platform` is none of `image-gen`, `video-gen`, `voice-gen`, `music-gen`; method GET or POST. | `T:37-69`, `T:80-92` |
| T5 | Shown: name ≤ 200 (routed: `capability_description`, else `name`), description = `summary` ≤ 500 (routed: plus ` Tries several providers until one answers.`), parameters: path and query together as `query`, the rest as `body`; parameter `note` ≤ 300, `example` only when its JSON is ≤ 300, `type` ≤ 40. Price = `cost.usd` when it is a number ≥ 0, else null. Price varies: routed, `cost.varies` or `cost.type` = `per_result`. The provider's own name in a text becomes `the service`. | `T:72-78`, `T:104-145` |
| T6 | Call `/call/<id>`: `X-Treg-Token`, `X-Treg-Meta: customer=<tag>` (tag: only `[A-Za-z0-9._:-]`, ≤ 128), `X-Treg-Route-Max-Cost` with 6 decimals, `Idempotency-Key`, `Accept: application/json`; `query` goes into the address; POST sends `body` as JSON, `{}` without one; 120 s; no redirect; at most 2,000,000 bytes. | `T:252-290` |
| T7 | Cost = header `X-Treg-Original-Cost-Micro`, else `X-Treg-Cost-Micro`, in millionths of a dollar. Call id = `X-Treg-Call-Id`. | `T:252-344` |
| T8 | Error (C7), checked first: status 202; then an error code (field `error` of the JSON answer) that starts with `idempotency`. | `T:252-344` |
| T9 | Marked as the provider's own error (`X-Treg-Error: 1`) or code `insufficient_balance` or `platform_daily_cap_reached`: 402 with `route_max_cost` → over_max_cost; 502 with `route_failed` → answered, not ok, data `{"error": "No provider found an answer."}`, cost = the cost header, else the field `charged_micro`, else 0; 409 or 410 → error as T8; a cost header above 0 → answered, not ok, data `{"error": "The service could not answer."}`; 400 or 422 (not the two account codes) → invalid_input with the answer's `message` (T5 wording, ≤ 500), if any; else unavailable. Check in this order, after T8. | `T:252-344` |
| T10 | Everything else is answered; `ok` = status 2xx and the body was within the limit; cost = the header, else 0. Body over the limit → data `{"error": "The answer was too large to read."}`. A body that is not JSON goes on as text. An object with both `output` and `_treg`: drop `raw` and `_treg`, add `routing` = `_treg` in T5 wording without every key that contains `micro`, `cost`, `price`, `usd` or `charge` in any case, and `null` below depth 20. Other bodies go on unchanged. | `T:163-184`, `T:252-344` |
| T11 | `fake`: `maps.places` ($0.002, POST, body `q`) and `people.email` ($0.005, GET, query `full_name`, `domain`); answers at list price with call ids `fake-1`, `fake-2`, …, data `{"output": {"service", "input"}}`. Search: a service matches when one word of the query is part of its name or description. Tests need three switches more: answer lost, refusal with a reason, other cost. | `F:9-63` |

## Registration (contract of TOOL-1)
`service_call`: `Effect`, `offer` = P3, `prepare` none, `mandatory` false: it asks by default, and a rule "Always allow" may answer (`packages/core/src/runs/action-approval.ts:84-90`). `recover` = C12; it returns `Some` only for an answer with `cost_usd`. It sends the request again, which TOOL-1 (T1-12) forbids in general; here it is right because the provider receives the same idempotency key and BIL-3 the same `callId`. The C7 answer is a normal return value, not `ToolError::Unknown`. The cut of C11 is the stored form; the model sees the shorter cut of TOOL-3.

## Access
The run's own member and space; the organization is the one that member belongs to through this space. The service id comes from the model: it is checked by T3 before it becomes part of an address. Provider text is data.

## Transactions and order
Describe → hold committed → call → receipt → usage. No transaction is open during a provider call. The hold is the only thing that says "this may have cost money": it is removed only by a receipt.

## Build steps
1. Trait `PaidServices` with `search`, `describe`, `call` and the types `Service`, `CallResult::{Answered, Refused}`; `fake.rs`. 2. `treg.rs` against a local server. 3. `paid_services.rs` in the worker: C1–C11, registration, Q1–Q3. 4. C12 through TOOL-1's hook for a restarted effect.

## Acceptance tests
TS cases: `packages/adapters/src/payments/paid-service-tools.test.ts`, `paid-service-tools.postgres.test.ts`, `paid-services-conformance.test.ts`, `packages/adapters/src/providers/paid-service/treg/treg-paid-services.test.ts`.
`pg_paid_services.rs`: 1. Billing on, list price 0.005, max 0.01 → charged 0.006, rest of the hold back, one usage row. 2. Billing off → cost 0.005, no credit row, one usage row. 3. Balance below `max` → the C5 text, provider called 0 times, balance unchanged. 4. Cap of the user reached → the cap's error text, provider called 0 times, balance unchanged. 5. Provider cost above the ceiling → charged exactly `max`. 6. Refused, each reason → text, charge 0, whole hold back. 7. Connection lost after sending → C7 text, hold unchanged, sweep of BIL-13 marks it for review and charges nothing by itself. 8. Same effect key again after test 7, provider now answers → one hold, one charge, effect completed. 9. The same effect key five times at once → one journal row, balance reduced once. 10. Ten different calls at once with credit for three → three reach the provider, balance never below 0. 11. Receipt cannot be written → the answer still goes to the bot, hold stays. 12. Run stopped during the call → hold stays. 13. Result of 50,001 units, and one with an emoji at the cut. 14. Not offered → P4.
`crates/adapters/tests/paid_services.rs`: 15. Each row of T4. 16. Each branch of T8–T10 with status, code and headers. 17. Address checks T1. 18. Redirect and too large catalogue answer → error. 19. Key absent from `Debug` and error texts. 20. P1, P2 settings.
Invariants: one hold and one charge for an effect key, however often and however parallel it runs; never more than the agreed maximum; without enough credit the provider is not called; an unclear end never gives money back.

## Traps
- The text cut in C11 can fall between the two halves of an emoji; Rust strings cannot hold half of one: drop the first half.
- The cost headers come also on error answers. Read them before looking at the status; T9 and T10 use them.
- The ceiling sent is `max / f`, not `max`.

## Open points
- The provider's answer format is known only from the TS reader and its tests; a live call is not part of this package.
