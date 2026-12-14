# BIL-13 · Paid model calls in a run: the check before, the charge around each call, the sweep after

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-1, BIL-2, BIL-3, BIL-8, BIL-10 (`model_funding_access`); MTG-1 (`leases.rs`); TOOL-3 (`trait ModelCall`); MOD-1 and the models package that opens the connection; `crates/model-access` (foundation crate) |
| Grade | **C** money and concurrency. Tests 1–24 are written by Ari or Opus before the run |
| Size | 0 procedures · about 1,250 new lines |
| Files you may create or edit | new `crates/adapters/src/model_charge/{mod,observer,count,price}.rs`; new `crates/db/src/billing/{call_recovery,balance_audit}.rs`; `crates/db/src/billing/mod.rs` (module lines); new `bins/worker/src/billing/{mod,access,metered_model,sweep}.rs`; new `crates/adapters/tests/model_charge.rs`, `crates/db/tests/pg_call_recovery.rs`, `bins/worker/tests/pg_run_billing.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod model_charge;` · `bins/worker/src/lib.rs`: `pub mod billing;` · `bins/worker/src/main.rs`: one line that spawns `billing::sweep::spawn(pool, stopping.clone())` · `bins/worker/src/dispatch.rs`: one call to `billing::access::check` before the model key is opened, one call that wraps the run's `ModelCall` |

## Scope
1. Before a run opens a model key: may this member use a model here?
2. Around every request to a model that the deployment pays for: hold, receipt, usage record.
3. A repeating sweep in the worker: expire credits, resolve calls that have no final cost, compare balances with the journal.

Not here: the database functions behind it (BIL-2, BIL-3); computers, media and voice (BIL-14); paid services (BIL-19); which model a run uses and what the catalog charges (models area); helper runs, meetings, page revisions and team chat call `access::check` from their own packages. Product analytics (`model_credit_grant_spent`) does not exist in Rust and is not added.

## Today in Rust
- `crates/adapters/src/pi_runtime.rs` sends the request and emits `AgentRuntimeEvent::Usage` with `call_id: None`. No run stores usage or money. TOOL-3 moves the loop to `pi_loop` behind `ModelCall`.
- `bins/worker/src` has no repeating housekeeping task; ACC-2 adds the pattern `spawn(pool, stopping)`.
- BIL-3: `reserve_model_credits`, `settle`, `record_receipt`, `has_final_cost`, `record_usage`, constants in `crates/core/src/runs/run_error.rs`.

## Tables
`model_credit_accounts` (`mode`, `balanceMicros`, `auditedMicros`, `auditedBefore`), `model_credit_lots`, `model_credit_entries` (call columns, BIL-3), `usage_records`, `billing_audit_events`, `deployment_settings` (row `default`, `modelCreditsEnabled`), `runs` (`status`, `leaseExpiresAt`, `error`).

## Behaviour
TS: `O` = `packages/adapters/src/models/credits/model-credit-observer.ts`, `R` = `packages/adapters/src/models/credits/model-credit-reconciler.ts`, `P` = `packages/adapters/src/runtime/pi/usage/pi-usage.ts`, `F` = `packages/adapters/src/model-credits/offerings.ts`, `T` = `packages/adapters/src/runs/turn/run-model-start.ts`, `M` = `packages/adapters/src/runs/turn/run-model.ts`, `J` = `packages/adapters/src/runs/wakeups/job-reconciler.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| A1 | Billing is on for a run when `deployment_settings.modelCreditsEnabled` is true. Off → no check, no charge, usage is recorded as `customer` (U1 of BIL-3). | `M:173-185` |
| A2 | Billing on, and the model is not an organization's shared connection, and `model_funding_access` of BIL-10 says no → the run fails with `Subscribe in Billing to keep running bots.` (`MODEL_ACCESS_REQUIRED`). This is an account failure: no retry, no server error in the log. It happens before a stored key is opened. | `T:97-129` |
| A3 | A request is charged only when it uses a key of the deployment and billing is on. A key of the member or of the organization is never charged; its usage row says `customer`, without `billing`. | `M:249-259` |
| O1 | Opening the observer, once per run: the member's organization; none → `Model credit account is unavailable`. Mode is not `credits` and the balance is 0 or less → `HOSTED_MODEL_CREDITS_REQUIRED`. | `O:32-41` |
| O2 | Before a call, with a list of approved offerings configured: the provider and model must be in it, else `This model requires a personal connection`. An offering with an output price above 0 and a call without an output limit → `This protocol requires a zero output tariff`. | `O:47-54` |
| O3 | Highest cost = the offering's price applied to the estimate, else the call's own maximum, else unknown. Unknown reaches `reserve_model_credits` as an invalid price and gives `MODEL_UNPRICED`. | `O:55-66` |
| O4 | Attribution of the hold: `callId`, user, space, run, provider, model. With an offering price the entry also stores the price snapshot, `usageSource = "pending"`, cost NULL. | `O:67-87` |
| O5 | After a call: no usage → a receipt of 0 tokens, cost 0, `not-started`. With an offering the receipt is priced by O7. Store it with `record_receipt` and return the priced usage. | `O:89-107` |
| O6 | The provider's request id is written only while the entry has none. | `O:109-113` |
| O7 | Offering price: `input`, `output`, `cacheRead`, `cacheWrite` in dollars per million; usage source `provider-rejection` (or not started) costs 0; a missing token count leaves the cost NULL; a known cost has source `deployment-tariff`, version `deployment-tariff:<offering id>` and a snapshot with the rates, `creditOfferingId` and `connectionId`. | `F:87-120` |
| P1 | Order for each request: stop when the run is cancelled → count the input → hold → stop again when cancelled (the hold gets the O5 receipt) → send. Nothing is sent without a committed hold. | `P:479-510` |
| P2 | One hold per HTTP request. With a hold the HTTP client does not repeat a request by itself; a repeat is a new call with a new `callId`. | `P:514-522` |
| P3 | Request id: the first non-empty text of at most 256 characters, from the header `x-generation-id` or the first event's id. Reported once. | `P:147-161` |
| P4 | Highest cost of a call: every rate of every tier must be finite and 0 or more, and at least one above 0, else unknown. Input at the largest of `input`, `cacheRead`, `cacheWrite` (cache write for one hour counts twice), plus the output limit at the highest output rate, per million. | `P:740-769` |
| P5 | The receipt is stored before the usage event and before the final event reach the loop. | `P:626-646` |
| P6 | Failed request: when a request was sent, store a receipt with what is known; when it was not sent, cost 0 and `not-started`. If storing fails, that error replaces the original one and no usage event is sent. | `P:649-680` |
| P7 | The receipt keeps `countedTokens`: estimated input, output counted from the text received (answer, thinking, tool names and their JSON arguments), and for a cancelled run `ifStopped` with the higher estimate. | `P:442-464, :725-737` |
| P8 | After P5 the worker calls `record_usage` (BIL-3 U1) with the same `callId`, `billing = credits`, operation id = run id. | `M:249-259` |
| S1 | The sweep: every 30 s, only in the process that holds lease `billing-sweep`. A pass that is still running makes the next tick do nothing. A failed pass is logged and the loop goes on. | `J:112-195` |
| S2 | Expire: up to 25 lots with `expiresAt <= now` and available credit; per organization once `expire_lots` (BIL-2). | `R:198-204` |
| S3 | Take up to 5 entries that are `pending`, due, with a `callId`; oldest due first, then id. Claim each by id, unchanged `auditRevision` and state `pending`: due time = now + 120 s, attempts + 1. Not claimed → skip. | `R:205-227` |
| S4 | `last` = the attempts before the claim were 5 or more. Missing `callId`, user, space, provider or model → reason `Legacy reservation requires manual attribution`. | `R:232-237` |
| S5 | The price snapshot of the entry decides the price, never today's configuration. Its id must match its version, else `Stored customer tariff identity does not match`. | `R:54-92, :241` |
| S6 | Ask the provider when its request id is known, a lookup exists for this provider, and (with an offering) the stored cost is not final. An answer replaces the counts; with an offering it is priced by O7 with source `provider-reconciled`. No answer → reason `provider has no usage for the request`. A lookup error fails the attempt unless it is the last. | `R:242-268` |
| S7 | A receipt that cannot be read is settled only by the provider's answer. | `R:269-271` |
| S8 | When the receipt is missing or still `pending` on the last attempt, or has `ifStopped`: read the run. `stopped` = run gone, or `cancelled` with `error` NULL. `running` = no receipt yet, status `leased` or `running`, lease still valid → wait, reason `call is still running`. | `R:272-294` |
| S9 | A paid service (provider `services`) without a receipt is never settled by a guess: reason `paid service call did not finish`. | `R:295-298` |
| S10 | Fallback cost, when the cost is not final, not running, no offering, not S9, and (last attempt, or a receipt exists that cannot be looked up): S11. | `R:299-320` |
| S11 | Known cost, else tokens × the snapshot rates: cache read and cache write at their rates; input = reported input at `input`, else counted input minus cache buckets at `cacheRead` (or `input` when that is 0), and at `input` when stopped; output = the larger of reported and counted. Never more than the hold. Source `reconciled-estimate`. Tokens above 0 and no rate above 0 → no fallback, reason `no price for the counted tokens`. No tokens → 0. | `R:117-180` |
| S12 | With a cost, and (entry still pending, or found now, or final): offering + found now → `record_receipt` first; then `record_usage(…, reconcile = true)`, `billing = credits`, operation id = run or `callId`. | `R:321-350` |
| S13 | Result: cost final → `complete`; not complete, not running and last → `needs_review` and an error in the log with call id, reason, provider, model, attempts; otherwise `pending`, due after `min(1 h, 30 s × 2^attempts before the claim)`. Written only while the state is still `pending`. | `R:358-383` |
| S14 | Balance check once an hour: accounts in pages of 25 by id, one page per pass. Per account, in one statement: add the journal amounts between the old checkpoint and "one hour ago" (milliseconds) to `auditedMicros` and move `auditedBefore`. | `R:183, :385-413` |
| S15 | An account differs when balance ≠ `auditedMicros` + journal since the checkpoint. At most 5 at a time: lock the account, sum the whole journal. Equal to the balance → only the checkpoint is counted again. Different → journal row source `balance:<org>:<uuid>`, kind `balance_rebuilt`, no amount, details `{"balanceMicros": "<text>", "expectedMicros": "<text>"}`; then the balance becomes the sum. Log an error with the organization id. | `R:414-467` |

## Access
No input from a person. User, space, organization and run come from the claimed run. All money tables are read and written in the system context.

## Transactions and order
Hold committed → request sent → receipt committed → usage transaction. No transaction is open while a provider is asked (P1, S6). The sweep claims, commits, asks, then settles in BIL-3's transaction. S15 uses one transaction per account with the account row locked first.

## Build steps
1. `price.rs` and `count.rs` (O7, P4, P7, S11): pure. 2. `trait ModelCallObserver { before_call, after_call, on_request_id }` in `model_charge/mod.rs` and `MeteredModelCall { inner, observer }` implementing `ModelCall`, tested with a fake model (P). 3. `metered_model.rs`: the observer on PostgreSQL (O). 4. `access.rs` (A) and the two lines in `dispatch.rs`. 5. `call_recovery.rs` (S3–S13), taking `trait UsageLookup { provider(), lookup(id) }`. 6. `balance_audit.rs` (S14, S15). 7. `sweep.rs`.

## Acceptance tests
TS cases: `packages/adapters/src/models/credits/model-credit-audit.postgres.test.ts` and the tests beside `O`, `P`, `R`. After each PostgreSQL case: balance = sum of entries = sum of the organization's journal.

`model_charge.rs`: 1. P1 order with a recording observer, also when cancelled before and after the hold. 2. Two HTTP attempts → two holds with different ids. 3. P3, P4 tables of cases. 4. Error after sending → receipt with counted tokens; error before sending → `not-started`. 5. A failing receipt store → its error, no usage event. 6. S11 with each bucket missing, `ifStopped`, a cost above the hold, no rates.

`pg_run_billing.rs`: 7. No plan → the run fails with the A2 text, no key opened, no request. 8. Own key → no hold, usage row `customer`. 9. Billing off → no account is created. 10. Balance 1 dollar, two runs at once, each holding 0.7 → one request sent, the other fails with `MODEL_CREDITS_EXHAUSTED`. 11. A run of three calls → three entries, one usage row each, balance lower by the sum. 12. The worker is stopped between request and receipt; a second worker's run continues → the first hold stays and is resolved by the sweep once. 13. The event that carries usage is delivered twice → charged once. 14. A model outside the offerings → the O2 text, no hold. 15. A former member's queued run → A2.

`pg_call_recovery.rs`: 16. Receipt stored, usage not → settled at the receipt cost after 10 minutes. 17. Two sweeps at once → the provider is asked once, settled once. 18. A request id without receipt → the provider's cost, exactly once. 19. Withdrawn offering → priced from the snapshot. 20. Never sent → the whole hold is back. 21. No evidence: after the sixth attempt (clock moved) the fallback or `needs_review`; a running run waits. 22. Real usage arrives after the fallback → real cost, the journal keeps both. 23. Paid service without receipt → `needs_review`, hold kept. 24. Balance changed by hand → rebuilt, one `balance_rebuilt` row; checkpoint wrong but balance right → no row; a journal row younger than an hour is counted once over two passes.
Invariants with concurrency and repeats (numbers = the tests above): every request to a paid model has a hold before it is sent (1, 10); it is charged once, also when the worker stops or the event is repeated (12, 13, 16–18); without evidence a hold is never quietly given back (21, 23); after every case balance = entries = journal.

## Traps
- `callId` is also the entry id and the key of the usage row. Create it before the hold and use it everywhere.
- `attempts ≥ 5` reads the value before the claim: the sixth claim is the last.
- The sum in S14 is `numeric`; cast it to `bigint`. `auditedBefore` has millisecond precision; a finer cut counts rows twice.
- `error IS NULL` decides between "stopped by its user" and "stopped by the system" in S8.
- A cancelled run must still run P6: do not drop the future at the cancel.

## Open points
- The provider's usage lookup (one fixed address per provider) belongs to the models area. Until it exists the sweep runs without one and S6 is skipped; tests use a fake.
- The per-call maximum price comes from the model catalog (MOD-1). Report its Rust name before step 3.
