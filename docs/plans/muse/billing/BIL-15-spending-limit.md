# BIL-15 · A person's limit on what their bots may pay, and the count behind it

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area; MTG-1 (`leases::advisory_lock`, form `Joined`) |
| Grade | **C** money and concurrency. Tests 1–14 are written by Ari or Opus before the run |
| Size | 3 procedures · about 750 new lines |
| Files you may create or edit | new `crates/db/src/billing/spending.rs`; `crates/db/src/billing/mod.rs` (module line); new `crates/core/src/billing/{mod,page_amount,spending_text}.rs`; new `bins/api/src/spending_pg.rs`; new `crates/db/tests/pg_spending.rs`, `bins/api/tests/pg_spending_limit.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod billing;` (if missing) · `bins/api/src/lib.rs`: `pub mod spending_pg;` · `bins/api/src/app.rs`: one merge line in the PostgreSQL branch · `pg_procedures.rs`: `spendingLimit/get`, `spendingLimit/payments`, `spendingLimit/set` |

## Scope
- `spendingLimit/get`, `spendingLimit/set`, `spendingLimit/payments`.
- The functions that count a payment before it happens, release it when no money moved, and give the refusal text. Used by BIL-17 (wallet purchases), BIL-18 (a pay click on a page) and ORG-7 (deleting a space).
- Reading an amount from the text of a checkout page.

Not here: the wallet (BIL-16), purchases (BIL-17), what a click on a page costs (BIL-18). Credits and subscriptions are something else: this limit covers money paid to shops.

## Today in Rust
`bins/api/src/rpc_billing2.rs` answers from memory: `spending_period_start_ms` (:3133) and `spending_currency_str` (:3208). Move the period function to `crates/core/src/billing/` only when it is pure and gives the results of test 4; otherwise write it there new. Types: `crates/contracts/src/billing.rs:461-500, :938`.

## Tables
- `spending_limits`: `userId` (key), `amount` INTEGER, `currency`, `period`, `startsAt`, `updatedAt`.
- `payments`: `id`, `operationKey` unique, `userId`, `spaceId`, `botId`, `threadId`, `site`, `amount` INTEGER, `currency`, `releasedAt`, `createdAt`. No foreign keys: a deleted space or bot leaves the rows.
- Read only: `user.timezone`, `vault_credentials.auth`, `payment_wallets`, `purchases`, `bots`, `space_members`.

## Behaviour
TS: `D` = `packages/db/src/billing/spending.ts`, `K` = `packages/core/src/billing/spending.ts`, `G` = `packages/adapters/src/billing/spending-gate.ts`, `Z` = `packages/contracts/src/billing/payments.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| L1 | A limit: `amount` whole number 1 to 100,000,000 in minor units, `currency` `usd`, `eur`, `gbp` or `ils`, `period` `day`, `week`, `month` or `none`. Unknown fields are refused. | `Z:122-144` |
| L2 | A stored row that breaks L1 still limits: amount cut to 1…100,000,000, unknown currency → `usd`, unknown period → `none`. A warning without values is logged. | `D:48-69` |
| L3 | Period start in the person's time zone (`UTC` when NULL or empty): today's midnight; Monday's midnight; midnight of the 1st; for `none` the row's `startsAt`. A midnight that does not exist that day → the date's UTC midnight. | `K:75-92` |
| L4 | `spent` = sum of `amount` of the person's payments in the limit's currency, not released, created at or after the period start; across all spaces and bots. 0 when none. | `D:71-84` |
| L5 | Verdict: no limit → allowed. Amount unknown or another currency → `unchecked`. `spent + amount > limit` → `over_limit`; equal is allowed. | `D:86-99` |
| C1 | `check_payment`: the verdict now, without writing. | `D:102-109` |
| C2 | `record_payment`: one transaction. Lock `spending:<userId>` (MTG-1 form `Joined`, namespace `spending`). Read the clock after the lock. A row with this `operationKey` that is not released → allowed, nothing changes. Then L5. Refused → nothing is written. Allowed with unknown amount or currency (only possible without a limit) → nothing is written. | `D:116-132` |
| C3 | Else insert, or for a released row with the same key: write all fields again, `releasedAt` NULL, `createdAt` = now. `site` is cut to 253 characters. | `D:133-148` |
| C4 | `release_payment(operationKey)`: `releasedAt` = now when NULL. Repeats change nothing. | `D:152-160` |
| C5 | `release_pending_space_payments(tx, space)`: release the payments of the space's purchases in `pending_approval` or `needs_action`. Approved ones keep counting. Runs inside the deletion of the space, before its purchases go. | `D:168-181` |
| C6 | `release_unpaid(operationKey, status)`: C4 for `denied`, `expired`, `canceled`, `failed`; nothing for any other status. | `G:81-96` |
| T1 | Refusal text `unchecked`: `The total couldn't be read in <CUR>, the currency of the user's spending limit, so it can't be counted against it and nothing was paid. Don't retry; tell the user.` (`<CUR>` upper case) | `G:13-14` |
| T2 | Refusal text `over_limit`: `This would go over the user's spending limit of <limit> <period> (<spent> spent), so nothing was paid. Don't retry; tell the user.` Period words: `a day`, `a week`, `a month`, `in total`. | `G:7, :15` |
| T3 | Money text as `en-US`: `$1,234.50`, `€12.00`, `£5.00`, `₪50.00`; thousands with commas, always two decimals. | `K:98-120` |
| G1 | `get` → `{limit, spent, shown}`. `spent` 0 without a limit. `shown` = a limit exists, or the person has a saved card (`vault_credentials.auth->>'type' = 'card'`, any space), or a wallet with status `connected`, or any payment that is not released. | `D:184-220` |
| G2 | `payments` → up to 50 that are not released, newest first, then id descending: `{id, site, amount, currency, botName, createdAt}`. `botName` only for bots in spaces the person belongs to now; else null. Names are read across spaces in the system context, limited to those ids. | `D:226-252` |
| G3 | `set` with `limit: null` deletes the row; no row is fine. With a limit: insert or update under the lock of C2. `startsAt` = now on insert and when the new period is `none` and the old one was not; otherwise unchanged. Returns the state of G1. | `D:258-282`; `apps/api/src/routes/spending-limit.ts:8-18` |
| P1 | `parse_page_amount(text)` → minor units and currency, or nothing. Over 1,000 characters → nothing. Exactly one of the four currencies must be named: `$` or `USD`; `€` or `EUR`; `£` or `GBP`; `₪`, `ILS`, `NIS`, `ש"ח` (also with `״`). One of `¥ ₩ ₹ ₽ ₺ ₴ ฿ ₫` → nothing. | `K:5-34` |
| P2 | Exactly one number, found with the pattern in `K:16`. Forms: groups of three with one separator and an optional other separator with 1–2 decimals; or plain digits with optional 1–2 decimals; the whole part may be missing (`.99`). `$1.234` is 1,234 dollars. More than 2,147,483,647 → nothing. | `K:35-57` |

## Access
All three procedures need a signed-in person and use only their id; the space does not matter. Nobody else's limit or payments can be read. `set` and `get` work for a person in any space they belong to.

## Transactions and order
`record_payment` and `set` take the same lock first, so a payment is judged either by the old limit and counted, or by the new one. Advisory lock → `spending_limits` → `payments`. Release takes no lock. The caller records before money can move and releases only when it is certain that none did.

## Build steps
1. `page_amount.rs`, `spending_text.rs` (P, T, L3). 2. `spending.rs` (L, C). 3. The three procedures. Each with its cases.

## Acceptance tests
TS cases: `packages/core/src/billing/spending.test.ts`, `packages/db/src/billing/spending.postgres.test.ts`, `packages/adapters/src/billing/spending-gate.test.ts`, `apps/api/src/billing/spending-limit-router.test.ts`.
`pg_spending.rs`: 1. Limit 100, ten payments of 30 at once → three recorded, seven `over_limit`, sum 90. 2. The same `operationKey` from eight connections → one row. 3. Exactly the limit passes, one more cent does not. 4. Period start for New York, Jerusalem and a zone where midnight is skipped; Sunday belongs to the week that began on Monday. 5. A payment that waits for the lock over midnight counts in the new day. 6. `set` to a lower limit while a payment waits: either order is consistent; never counted against neither. 7. Release, release again, record again with the same key → counted once with the new time. 8. Unknown amount: with a limit `unchecked`, without one allowed and not stored. 9. Other currency → `unchecked`; payments in it do not add to `spent`. 10. Broken stored row → strictest reading. 11. `release_pending_space_payments`: pending released, approved kept, another space untouched.
`pg_spending_limit.rs`: 12. set, get, restart, get. 13. `none` → `month` → `none` restarts the count; changing only the amount does not. 14. Two persons do not see each other; a former member still sees own payments with `botName` null; signed out → `UNAUTHORIZED`. 15. Amount 0, 100,000,001, 1.5, an unknown currency, an extra field → the validation error of the contract. 16. More than 50 payments.
Invariants with concurrency: the counted sum of a period never exceeds the limit; one operation counts at most once.

## Traps
- `SUM(INTEGER)` is BIGINT; `spent` can be above `i32`.
- `createdAt` uses the clock read after the lock. `now()` of the transaction is the time before the wait: use `clock_timestamp()` or a value read after the lock.
- Compare the period start with `>=`.

## Open points
- `vault_credentials` is written by the models and secrets area. Until then `shown` is true only through the other three reasons.
