# BIL-2 · The credit wallet: accounts, purchases, lots, expiry, grants

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-1 (verification tests; triggers already in base schema), example area |
| Grade | **C** money. The tests below are written by Ari or Opus before the run |
| Size | 0 procedures · about 1,200 new lines |
| Files you may create or edit | new `crates/db/src/billing/mod.rs`, `crates/db/src/billing/credit_account.rs`, `crates/db/src/billing/credit_lots.rs`, `crates/db/src/billing/credit_purchase.rs`, `crates/db/src/billing/credit_grant.rs`; new `crates/db/tests/pg_credit_ledger.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod billing;` |

## Scope
The repository every money package uses: read or create a credit account, sync the purchases the payment provider lists, split credits into lots with their own expiry, expire them, hold and give back disputed credits, the one-time grant of an own-key plan, the onboarding reward grant, and removal of an account. No procedure, no provider call.

Not here: reserving and settling model calls, the usage record, the usage cap (BIL-3); reading the provider (BIL-6); who may call (later packages); the caller of the grants: e-mail jobs and onboarding belong to the messaging and account plans.

## Today in Rust
Nothing writes these tables. `bins/api/src/rpc_billing2.rs` keeps a balance in memory; nothing of it is reusable here. Helpers of the example area and foundation to reuse: `pg_row::new_row_id`, `pg_timestamp::{utc_timestamp, iso_millis}`, `rakazo_db::system_tx` (`00-common.md`).

## Tables
- `model_credit_accounts`: `organizationId` PK, `mode` (NULL, `'credits'`, `'byok'`), `balanceMicros` BIGINT, `pendingCreditCheckout` BOOL, `byokFreeUntil`, `grantSpentAt`, `purchaseReadsStarted` BIGINT, `purchaseReadApplied` BIGINT, `auditedMicros` BIGINT, `auditedBefore`, `createdAt`, `updatedAt` (no default).
- `model_credit_entries`: `id`, `organizationId`, `source` unique, `amountMicros`, `disputedMicros`, `purchaseRead`, `pending`, `callId` unique, `userId`, `spaceId`, `runId`, `provider`, `model`, `providerRequestId`, `usage` JSONB, `reconciliationState`, `reconciliationAttempts`, `nextReconcileAt`, `auditRevision`, `allocations` JSONB, `fundedMicros`, `createdAt`.
- `model_credit_lots`: `id`, `organizationId`, `amountMicros`, `availableMicros`, `usedMicros`, `expiredMicros`, `expiresAt`, `auditRevision`, `createdAt`.
- `user.modelCreditGrantedAt`, `member.role`, `billing_accounts` (`status`, `creditAmountCents`, `cancelAtPeriodEnd`).
- `allocations` JSON: an array of `{"lotId": string, "amountMicros": string}`; the amount is a decimal string matching `^-?\d+$`. Other keys in an element are allowed and kept when the row is not rewritten. NULL and `[]` are different: NULL means "not yet classified".

## Behaviour
TS root: `/home/michel/projects/rakazo/packages/db/src/billing/`. 1 dollar = 1,000,000 micros, 1 cent = 10,000 micros. All amounts are `i64`; every addition, subtraction and multiplication is checked, an overflow is an error.

| Id | Rule | TS file:line |
|---|---|---|
| L1 | `credit_account(org)` returns the row and creates it when missing. Two callers at once get the same row. | `model-credits.ts:25-37` |
| L2 | `unexpired_credit_account(org, now)` reads one snapshot (repeatable read) and returns the balance without credits that have lapsed but are not yet expired in the table: `funded = max(balance,0)`; `unsynced = sum(available of all lots) − funded`; `expiring = sum(available of lots with expiresAt ≤ now) − max(unsynced,0)`; result = `balance − max(expiring,0)`. It writes nothing except L1. | `:43-70` |
| L3 | `monthly_credit_usage(org, now)`: from lots with `expiresAt > now` or no expiry. The current period is the set of lots with the latest `expiresAt`. None, or their granted total ≤ 0 → nothing. `used_percent = 100 − floor(available × 10000 / granted) / 100`, limited to 0–100; `resets_at`; `extra_micros` = available of lots without expiry. | `:77-98` |
| P1 | `reconcile_credit_purchase(org, purchase{id, amount_cents, disputed_cents, expires_at}, now, read)`: amounts must be integers ≥ 0 → otherwise `Invalid credit purchase`. | `:108-122` |
| P2 | Lock the account row. When `read` is given and is lower than `purchaseReadApplied`, do nothing and return 0. | `:125-127` |
| P3 | Then run S1 (prepare) and E1 (expire). Then load the entry with source `purchase:<id>`. It belongs to another organization → `Credit purchase belongs to another account`. `read` lower than the entry's `purchaseRead` → return 0. | `:128-134` |
| P4 | `ceiling` = entry amount + entry disputed (existing entry only); `paid` = cents × 10,000; `kept` = the lower of ceiling and paid; `held` = disputed cents × 10,000; `amount = max(kept − held, 0)`; `disputed = kept − amount`. So a refund lowers the ceiling for good and a dispute only holds. | `:136-141` |
| P5 | No entry and `kept = 0` → write nothing, return 0. An unparsable expiry → `Invalid credit expiration`. | `:142-146` |
| P6 | Entry exists, amount and disputed unchanged, lot exists, expiry absent or equal → write nothing, return 0. | `:147-157` |
| P7 | Otherwise upsert the entry (amount, disputed, `purchaseRead` when `read` is given), add the difference to the balance, create the lot with the entry's id when missing (amount = available = amount, expiry), then R1 (resize) with amount and expiry. | `:158-183` |
| P8 | Debt of a purchase lot: `owed = max(used + expired − amount, 0)`. When the debt grew, take the growth from other lots (A1) and append those allocations to the purchase entry's `allocations`. When it shrank, return that much from the stored allocations (B1). Store `allocations` only when their total changed. | `:184-205` |
| P9 | Then S2 (balance sync). When the entry existed and the amount rose, a missing lot is created with the previous lot's expiry, or none. Then E1 again. Return the granted micros only for a purchase seen for the first time, else 0. | `:206-214` |
| P10 | `sync_credit_purchases(org, purchases)`: step one, before the provider is asked: `purchaseReadsStarted += 1` and return the new number; step two, after the answer: P1–P9 for each purchase in the given order with that number; step three: set `purchaseReadApplied` to the number when it is lower. An error in step two skips step three. Returns whether any call returned more than 0. | `:403-426` |
| S1 | `prepare_lots(org, now)` inside a locked account: (a) every `purchase:` entry whose lot is missing (and amount > 0) gets a lot with the entry's `createdAt` and no expiry; a lot whose amount differs is resized; order `createdAt`, `id`. (b) `call:` entries with `allocations` NULL and a negative amount, 100 at a time in order `createdAt`, `id`, get their allocations from lots that existed and had not lapsed at the entry's `createdAt`. (c) `call:` entries with `fundedMicros > max(−amount, 0)` return the excess (B1). (d) then S2. Returns the withheld micros. | `model-credit-lots.ts:41-128` |
| S1a | In (c) an entry whose `allocations` cannot be read is left untouched, its excess counts as withheld, one error log line per row and process with table, column and id, never the value. | `:101-118` |
| S2 | `sync_lot_balance(org, withheld, restored_expiry)`: `difference = max(balance − withheld, 0) − sum(available)`. Above 0: create a lot of that size with id `legacy:<uuid>` without expiry, or `restored:<uuid>` with the given expiry. Below 0: take it from the lots (A1 without a time limit) and link it to open disputes (S3). | `:135-164` |
| S3 | `cover_dispute_debt`: purchase entries with `disputedMicros > 0` and a lot debt, order `createdAt`, `id`; each takes from the repaid allocations what its stored allocations do not yet cover. Unreadable stored allocations: skip that entry, log once. | `:170-210` |
| R1 | `resize_lot(id, amount, expiry)`: the lot has an expiry, one is given and they differ → `Credit service period changed`. Nothing to change → return. A cut removes expired value first: `expired = max(expired + amount − old amount, 0)`. `available = max(amount − used − expired, 0)`. Then write the expired total (E2). | `:213-234` |
| E1 | `expire_lots(org, now)`: every lot with `expiresAt ≤ now` and available > 0: move available into expired, then E2. | `:255-267` |
| E2 | `set_expired(lot, expired)`: one entry per lot with source `expiry:<lot id>` and amount `−expired`; the balance moves by the difference. | `:237-253` |
| E3 | `expire_credits(org, now)`: lock the account; no account → nothing; S1 then E1. | `model-credits.ts:388-400` |
| A1 | `allocate(org, amount, now, created_before)`: lots with available > 0, not lapsed at `now`, optionally created at or before a time; order `expiresAt` ascending with none last, `createdAt`, `id`; 32 at a time; move available to used. Returns the allocations, which may cover less than asked. | `model-credit-lots.ts:270-303` |
| B1 | `give_back(allocations, amount, now)`: from the last allocation to the first. `used −= returned`; `available = max(amount − used − expired, 0)`; a lapsed lot moves that into expired (E2). When this lowered a lot's debt, B2. Returns the allocations that still hold something. | `:306-336` |
| B2 | The lot belongs to a `purchase:` entry: give back the same amount from that entry's stored allocations (B1) and store the rest. | `:342-363` |
| G1 | `grant_model_credit(org, owner, now)`: 2,000,000 micros, id and source `grant:<org>`, lot with the same id, no expiry. Lock the account, then the billing account. | `model-credit-grant.ts:10-32` |
| G2 | An entry `grant:<org>` exists → `already-granted` when this owner has `modelCreditGrantedAt`, else `ineligible`. | `:33-39` |
| G3 | `ineligible` unless: billing status gives access (`active` or `trialing`), not cancelling, no monthly credit amount, account mode `byok`, the user has no `modelCreditGrantedAt`, and is an owner of this organization. | `:40-61` |
| G4 | The user is claimed with a conditional update (`modelCreditGrantedAt IS NULL`); no row → `ineligible`. Then S1, entry, balance, lot, S2. → `granted`. | `:62-81` |
| G5 | `holds_unspent_grant(org)`: lot `grant:<org>` has available > 0 and the mode is `byok`. `claim_first_grant_spend(org)`: sets `grantSpentAt` once, only when that lot has used > 0; true for exactly one caller. | `:84-115` |
| G6 | `grant_onboarding_reward(org, user, step, cents)`: source and id `grant:onboarding:<user>:<step>`, cents × 10,000, entry carries `userId`. Cents not an integer above 0 → `ineligible`. Entry exists in any organization → `already-granted`. Billing without access or cancelling → `ineligible`. A unique violation → `already-granted`. | `onboarding-reward.ts:14-79` |
| C1 | `close_credit_account(tx, org)`: deletes lots, entries and free tiers of the organization, then the account. On a TS-created database the cascade does the same; both leave the journal. | `schema.prisma` cascades of `ModelCreditAccount` |

## Access
Repository only. Callers check the owner (BIL-8). Use `rakazo_db::system_tx` from the foundation (`00-common.md`) instead of creating a billing-specific `system.rs`.

## Transactions and order
Each public function is one transaction. Lock order everywhere: account row `FOR UPDATE` → entry → lots (lots are protected by the account lock). Grants: account → billing account → user. Retry the transaction up to 3 times on SQLSTATE `40001` and `40P01` only. No provider call between begin and commit: P10 is three separate steps for that reason.

## Build steps
1. `system.rs`. Check: a nested call restores the earlier settings.
2. `credit_lots.rs`: `prepare_lots`, `sync_lot_balance`, `resize_lot`, `set_expired`, `expire_lots`, `allocate`, `give_back`, `read_allocations`, all `pub(crate)` on `&mut PgConnection`.
3. `credit_account.rs`: L1–L3, E3, C1. 4. `credit_purchase.rs`: P1–P10. 5. `credit_grant.rs`: G1–G6.
6. Check after each step: the group of cases below with the same letters.

## Acceptance tests
`crates/db/tests/pg_credit_ledger.rs`. After **every** case assert: balance = sum of entries = sum of the organization's journal amounts; no lot column below 0; sum of available ≤ max(balance, 0). Cases 14 and 17 change a row by hand first; there the assertions hold from the next ledger call on. The cases mirror `model-credits.postgres.test.ts` and `model-credit-grant.postgres.test.ts`.

Concurrency and repeats:
1. The same 1,000-cent purchase delivered four times at once → balance 10,000,000, one entry, one lot (P6, P7).
2. 2,000 then 500 then 2,000 cents → 5,000,000 (P4).
3. A slow older read that lands after a newer read: with a new dispute; with nothing changed; with a purchase first seen disputed; after a newer read failed half way → 0, 10,000,000, 0 and 5,000,000 micros in this order (P2, P3, P10).
4. Expiry and a purchase at once; two expiries at once → each lot expires once (E1, E2).
5. Two grants for one organization at once, and one owner granted in two organizations at once → one `granted` (G2, G4). The same onboarding step in two organizations at once → one `granted` (G6).
6. `claim_first_grant_spend` from five callers → one true (G5).

Disputes and expiry (each with its exact balance from TS `model-credits.postgres.test.ts:71-177` and `:287-416`):
7. 20 dollars, 15 spent, dispute of 20 → −15; won → 5; refund to 10 → −5 and stays.
8. A lost dispute (amount 0) keeps the credits gone. A purchase first seen disputed grants only when won.
9. A won dispute after the period ended expires at once (balance 0; lot: used 4, expired 6, available 0 dollars).
10. Spending covered by another month returns to that month with its expiry, in both orders of two disputes.
11. A returned repayment leaves `allocations = []`, and a later dispute still works.
12. A top-up is not touched by the expiry of a monthly lot; renewal does not refill an expired invoice; upgrades expire with their period; an expired payment refunded later gives −2 dollars, which a top-up repays.
13. A replay with another service period → `Credit service period changed`, balance unchanged.
Reads: 14. L2 gives the same number as the balance after E3, also when the balance is 5 dollars below the lots. 15. L3: 30 % used, extra 20 dollars; two live periods → the later one; nothing after renewal.
Old rows: 16. An entry with `allocations` NULL keeps its expiry (S1b). 17. An entry settled by the previous release (`fundedMicros` above cost) returns the rest (S1c). 18. The unreadable row of S1a: purchases and other calls continue, the excess cannot be spent, and it returns after repair.
19. `close_credit_account` removes rows and the journal stays. 20. Restart: a new pool reads the same balance.
Invariants with concurrency and repeats (numbers = the tests above): one source is credited once however often it is delivered (1, 5); the order of late reads does not change the end (3); a lot expires once (4); balance = entries = journal after every case.

## Traps
- `SUM` of a BIGINT is NUMERIC: cast to `::bigint`.
- Compare expiry times at millisecond precision; the Rust base stores microseconds.
- `allocations` order matters: B1 starts with the last one. Never sort.
- B1 changes the list it is given; read its total before the call (P8 compares with the old total).
- P9 passes "no expiry" and "no restored lot" as two different things: use `Option<Option<DateTime>>` or an enum.
- `updatedAt` of the account has no default: set it in the insert and in every update.
- Never insert journal rows here; the triggers of BIL-1 do it.

## Open points
- TS lets a deleted organization's lots cascade. Who calls `close_credit_account` is decided in the organization plan; until then no Rust path removes an account.
