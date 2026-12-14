# BIL-3 · Charging a model call: reserve, settle, receipt, usage record, cap

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-2 |
| Grade | **C** money. The tests below are written by Ari or Opus before the run |
| Size | 0 procedures · about 900 new lines |
| Files you may create or edit | new `crates/db/src/billing/model_charge.rs`, `crates/db/src/billing/usage_record.rs`, `crates/db/src/billing/credit_cap.rs`, `crates/db/src/billing/media_charge.rs`; `crates/db/src/billing/mod.rs` (module lines); new `crates/core/src/runs/run_error.rs` (five constants, see K1) and its module line in `crates/core/src/runs/mod.rs`; new `crates/db/tests/pg_model_charge.rs` |
| Shared lines | none |

## Scope
The database half of a paid model call: hold the maximum price before the call, keep a receipt, write the usage record, replace the hold by the real cost, correct it later, and enforce the optional usage cap of a user. Also the once-per-source charge of a generated image or video.

Not here: calling these functions from a run (BIL-13), the sweep that resolves unfinished calls (BIL-13), reading usage (BIL-4), the operator command that sets a cap (BIL-20).

## Today in Rust
- `crates/adapters/src/pi_runtime.rs` emits `AgentRuntimeEvent::Usage` with `call_id: None`; nothing stores it. No code writes `usage_records`.
- BIL-2: `prepare_lots`, `expire_lots`, `allocate`, `give_back`, `sync_lot_balance`, `read_allocations`, `credit_account`, `billing/system.rs`.

## Tables
- `model_credit_entries` as in BIL-2; the call columns `callId`, `userId`, `spaceId`, `runId`, `provider`, `model`, `providerRequestId`, `usage`, `reconciliationState` (`pending`, `complete`, `needs_review`), `reconciliationAttempts`, `nextReconcileAt`.
- `usage_records`: `id`, `fundingSource` (`customer`/`operator`, default `customer`), `spaceId`, `botId`, `userId`, `runId`, `provider`, `model`, `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`, `cacheWrite1hTokens`, `reasoningTokens`, `totalTokens` (INTEGER, nullable), `costUsd` DOUBLE, `providerRequestId`, `currency` default `usd`, `auditRevision`, `costSource`, `pricingVersion`, `pricingSnapshot` JSONB, `usageSource`, `callId` unique, `operationId`, `operationKind` default `answer`, `billing`, `parentRunId`, `agentId`, `createdAt`. No foreign keys: a deleted bot or run leaves the row.
- `user.modelCreditCapMicros` BIGINT nullable. `media_charges`: `id`, `organizationId`, `source` unique, `kind`, `amountMicros` INTEGER, `createdAt`.

## Behaviour
TS root `/home/michel/projects/rakazo/packages/db/src/billing/`.

| Id | Rule | TS file:line |
|---|---|---|
| K1 | Error texts, exactly: `HOSTED_MODEL_CREDITS_REQUIRED` = `Connect your own API key in Models or choose Rakazo credits in Billing.`; `MODEL_CREDITS_EXHAUSTED` = `Not enough model credits. Add credits in Billing or connect your own API key.`; `MODEL_UNPRICED` = `This model has no reliable price. Connect your own API key to use it.`; `MODEL_CREDIT_CAP_REACHED` = `Usage limit reached. Contact support to continue.`; `MODEL_ACCESS_REQUIRED` = `Subscribe in Billing to keep running bots.` | `packages/core/src/runs/run-error.ts:48-63` |
| R1 | `reserve_model_credits(org, max_cost_usd, attribution, now) -> entry id`. The price must be finite, above 0 and at most 10,000 → otherwise `MODEL_UNPRICED`. Micros = `ceil(usd × 1,000,000)`. | `model-credits.ts:219-236` |
| R2 | `callId` = the given one or a new UUID; entry id = `callId`; source = `call:<callId>`. | `:237-238` |
| R3 | One transaction. Lock the account row and read the user's cap in the same statement. | `:240-244` |
| R4 | An entry with this `callId` exists: other organization → `Model call belongs to another account`; a given `userId`, `spaceId`, `provider` or `model` differs → `Model call attribution changed`; a given `usage` differs from the stored JSON → `Model call funding snapshot changed`; otherwise return its id and change nothing, even when the cap or the balance is used up. | `:245-260` |
| R5 | Cap set and user given → K-cap check (C1). Then prepare lots, expire lots. | `:261-264` |
| R6 | Debit with the condition `balance >= amount + withheld`. No row → `MODEL_CREDITS_EXHAUSTED`. The account mode is not checked here. | `:265-269` |
| R7 | Allocate from lots; insert the entry: amount negative, `pending = true`, allocations, `fundedMicros` = allocated total, `reconciliationState = 'pending'`, `nextReconcileAt` = now + 5 minutes, all attribution columns and `usage`. | `:270-290` |
| S1 | `settle(tx, entry id, cost_usd, reconcile, now)`: cost NULL → nothing changes, the hold stays. Not finite or negative → `Invalid model cost`. Unknown id → nothing. | `:293-303` |
| S2 | Lock account, then entry; prepare and expire lots; reload. Not pending and not `reconcile` → nothing. Not pending and the same amount → nothing. | `:304-310` |
| S3 | New amount = `−ceil(cost × 1,000,000)`. Lower cost: return the difference to the lots, reduced by the part of the old amount that no lot had funded. Higher cost: take the rest from the lots, which may cover less; the balance can go below 0. | `:311-322` |
| S4 | Write entry (`pending = false`, amount, allocations, funded), move the balance by the difference, sync the lot balance. | `:323-331` |
| F1 | `has_final_cost(usage)`: cost known, finite, ≥ 0 and the cost source is `provider-reported`, `deployment-tariff`, `free-endpoint` or `reconciled-estimate`, or the cost is 0 and the usage source is `not-started` or `provider-rejected`. | `:344-358` |
| F2 | `record_receipt(id, usage)`: on a pending entry store `usage` and, when present, `providerRequestId`. A cost of 0 with usage source `not-started` or `provider-rejected` also settles at 0 and sets `nextReconcileAt` to now while the state is `pending`. | `:361-385` |
| U1 | `record_usage(event, attribution, reconcile)`: insert the usage row; a second one with the same `callId` is skipped. `fundingSource` default `customer`; `parentRunId` = given or `runId`; `operationKind` = attribution, else event, else `answer`; `billing` only when present. | `usage.ts:23-64` |
| U2 | `fundingSource = operator`: no credit entry is touched. With `reconcile` the observation columns of the row with that `callId`, user and space are updated. | `:65-78` |
| U3 | No credit entry for the call → done. User, space, provider or model differ from the entry → `Usage attribution does not match its credit reservation`, nothing is stored. | `:79-88` |
| U4 | Define `corrects` = not reconcile, stored cost source is `reconciled-estimate`, the event has a cost from another source. Define `keeps` = reconcile, the event's source is `reconciled-estimate`, the stored row has a cost from another source. | `:89-102` |
| U5 | Return without change when `keeps` and the stored cost is final, or when the entry is settled and `complete` and neither `reconcile` nor `corrects`. | `:103-110` |
| U6 | `keeps`: only the stored `costSource` becomes `reconciled-estimate`. Else with `reconcile` or `corrects`: all observation columns are overwritten. | `:111-121` |
| U7 | Settle with the stored cost (S1–S4, `reconcile` = reconcile or corrects) in the same transaction. Then the entry: state `complete` when `corrects` or the cost is final, else `pending`; `providerRequestId` when known; `nextReconcileAt` NULL when complete. | `:122-131` |
| U8 | The transaction is retried on `40001` and `40P01`, at most three attempts in all. | `database/transaction-retry.ts` |
| C1 | Cap: lock the user row; `committed` = −SUM(`amountMicros`) of journal rows with this `userId`, a `callId` and a source starting with `credit:`; `committed + reservation > cap` → `MODEL_CREDIT_CAP_REACHED`. Reaching the cap exactly is allowed. Cap NULL → no lock, no sum. | `model-credit-cap.ts:9-30` |
| C2 | `set_cap(user, cap or none)`: 0 to 10,000,000,000 micros, else `Usage cap must be between $0 and $10,000`. Lock the user, write, and add a journal row source `usage-cap:<uuid>`, kind `usage_cap_changed`, `userId`, `details = {"previousMicros": string or null, "capMicros": string or null, "by": "operator"}`. Returns cap, committed and remaining (never below 0, NULL without cap). | `:33-79` |
| M1 | `charge_media(tx, org, source, kind, micros)`: inserts once per `source`, a repeat changes nothing. `media_charged_since(org, time)`: sum, 0 when none. | `media-charges.ts:5-30` |

## Access
Repository only. The journal and `media_charges` are read and written in the system context (`billing/system.rs`); usage rows are written in the system context with the ids of the run, never with ids from a request.

## Transactions and order
Lock order: account → user (cap only) → entry → lots. `record_usage` locks nothing until it settles. A reservation commits before the provider is called; a receipt commits before the usage transaction. Nothing here calls a provider.

## Build steps
1. K1 constants. 2. `credit_cap.rs`. 3. `model_charge.rs` (R, S, F). 4. `usage_record.rs` (U) with `struct UsageObservation` mirroring the event. 5. `media_charge.rs`. Check each with its cases.

## Acceptance tests
`crates/db/tests/pg_model_charge.rs`. After every case: balance = sum of entries = sum of the organization's journal.
1. Wallet 10 dollars, two calls of 7 at once → one succeeds, balance 3,000,000 (R6).
2. Eight calls with the same `callId` at once → one entry, one debit, the same id (R4).
3. Replay with another organization, user, model or usage snapshot → the exact message of R4, nothing changed.
4. Reserve 4, settle 0.123456 twice at once → 9,876,544 (S2). Settle NULL keeps the hold; a later 0.125 → 9,875,000 of 10 after a hold of 2 (S1).
5. NaN, 0, −1 and 10,000.01 dollars → `MODEL_UNPRICED`; −1 as a cost → `Invalid model cost`.
6. Mode `byok` with a balance can reserve; the next one above the balance is refused (R6).
7. Hold 8 of a monthly 10, real cost 12 → balance −2 dollars; correction to 0 after expiry → balance 0 and no lot available (S3).
8. Hold 8 over an expiry, settle at 3: the old month does not come back, the new month keeps 10 (S3, BIL-2 B1).
9. Refund of the purchase while a call is open, settle at 1 → −1 dollar; a second purchase of 10 → available 9 (S3).
10. Expiry and reservation at once → the reservation fails, balance 0.
11. `record_usage` twice at once → one usage row, one `settlement`, one `usage` journal row (U1, U7).
12. Wrong user → the U3 message, no usage row, no usage journal row, balance unchanged.
13. Receipt `provider-rejected` at 0 → the whole hold is back; a second receipt changes nothing (F2).
14. Estimate, then provider cost with `reconcile` → journal has `usage`, `usage_correction` and `correction`; the first journal row still shows the estimate (U6).
15. Real usage first, fallback with `reconcile` second → the real cost stays (U5). An estimate first, fallback second → cost stays, source `reconciled-estimate`, entry complete (U6). Fallback first, real usage second → real cost (U4).
16. Operator usage with the same `callId` as a customer entry → the entry is untouched (U2).
17. Cap 2 dollars: calls of 1.5 in two organizations at once → one succeeds (C1). Cap reached exactly passes, one micro more fails. An unknown cost keeps counting. Deleting the first organization does not free the cap. Another user is unaffected. Journal rows `baseline:…` do not count.
18. Cap −1 and 10,000,000,001 → the C2 message; cap 0 writes the exact journal details.
19. `charge_media` with one source from five connections → one row, summed once (M1).
20. Restart between reserve and settle → settling by id still works.
Invariants with concurrency and repeats (numbers = the tests above): one hold for a `callId` (2); one settlement (4, 13); parallel holds never spend more than the balance (1) or the cap (17); one usage row and one charge for a repeated usage event (11, 19).

## Traps
- `ceil(usd × 1,000,000)` is computed in double precision, as in TS; do not go through a decimal type.
- R4 compares JSON values, not text: key order must not matter.
- `usage_records` columns are INTEGER: a provider number above `i32` is a decoding error to handle, not a wrap.
- The entry id of a call is the `callId`, which may be longer than a UUID (`media:<job>`, `service:<hash>`).
- The cap sum reads the journal, which is populated by the base schema's triggers (verified in BIL-1).

## Open points
- `usage` is stored with the JSON keys of the TypeScript `AgentUsage`. The Rust usage type must serialize with the same camel-case names; check `crates/adapters/src/types.rs` and report a difference.
