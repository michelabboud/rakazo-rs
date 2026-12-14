# BIL-7 · The payment provider client, part 2: checkouts, plan changes, cancel, and the offline stand-in

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-6 |
| Grade | **C** every call here can charge a card or end a plan |
| Size | 0 procedures · about 1,200 new lines |
| Files you may create or edit | new `crates/adapters/src/billing/stripe_writes.rs`, `crates/adapters/src/billing/stripe_prices.rs`, `crates/adapters/src/billing/emulator.rs`; `crates/adapters/src/billing/mod.rs` (module lines, trait implementation hook); `crates/adapters/tests/support/stripe_emulator.rs` (write endpoints); new `crates/adapters/tests/stripe_writes.rs`, `crates/adapters/tests/billing_conformance.rs` |
| Shared lines | none |

## Scope
The write half of the Stripe client, and `BillingEmulator`, the offline provider for development (`BILLING_EMULATOR=true`) and for the PostgreSQL tests of BIL-8 to BIL-12.

Not here: who may start a checkout and when (BIL-11), choosing the provider at start-up (BIL-9), operator refunds (BIL-20).

## Today in Rust
Transport, types, errors and reads from BIL-6. Plan terms: `rakazo_contracts::billing::byok_tier_terms` and `byok_tier_price_cents`.

## Tables
None.

## Behaviour
TS: `S` = `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`, `E` = `packages/adapters/src/billing/billing-emulator.ts`. "Live subscriptions", "holds" and "grants access" as in BIL-6 R2–R4.

| Id | Rule | TS file:line |
|---|---|---|
| W1 | `create_customer(email, org)`: metadata `organization_id`. | `S:192-200` |
| W2 | `expire_open_checkouts(customer)`: list open sessions (100), expire each one not seen yet, repeat until a page brings nothing new. `expire_checkout(id)`: an `invalid_request_error` means it is no longer open and is fine; other errors are returned. | `S:876-901` |
| W3 | `create_checkout` (seat plan): needs the price id; expire open sessions; then any subscription that holds → checkout-completed error. Form: `mode=subscription`, customer, one line with price and quantity = seats, `payment_method_collection=always`, `allow_promotion_codes=true`, `subscription_data[billing_mode][type]=classic`, trial days only when given, success and cancel address. | `S:202-226` |
| W4 | `create_credit_checkout`: the amount must be one that is sold now, else `Invalid credit amount`, before any request. | `S:228-230` |
| W5 | Monthly: expire open sessions, then a live subscription that holds and is not the own-key plan → checkout-completed error. A one-time purchase does neither. | `S:231-240` |
| W6 | Form of W4: `mode` `subscription` or `payment`; `allowed_payment_method_types[0]=card`; `payment_method_options[card][request_three_d_secure]=any`; `adaptive_pricing[enabled]=false`; metadata `rakazo_credit_cents`. Monthly: price from W14 with key `rakazo_monthly_credits_<cents>` and name `Rakazo monthly model credits`, the same metadata and `billing_mode classic` in `subscription_data`. One-time: inline price `usd`, product `Rakazo model credits`, metadata in `payment_intent_data`, `invoice_creation[enabled]=true`. | `S:241-277` |
| W7 | `set_monthly_credits(customer, cents)`: amount check as W4; find the subscription with a held credit amount that holds; none → no-monthly-credits error; same amount → nothing. Update the item to the new price, metadata to the new amount, `payment_behavior=error_if_incomplete`, `proration_behavior` `always_invoice` for more and `none` for less. | `S:280-309` |
| W8 | A 402 answer to W7, W10 or W12 → "The card was not charged" error. | `S:1257-1261` |
| W9 | `create_byok_checkout`: expire open sessions; any subscription that holds → checkout-completed error. Card only, no adaptive pricing, promotion codes allowed, one line with the own-key price (W15), metadata `rakazo_plan=byok` on session and subscription, trial days only when given. Interval default month, tier default standard. | `S:311-349` |
| W10 | `change_byok_plan(customer, subscription, from, to, resume) -> bool`: read the subscriptions again. Return false without a charge unless all hold: it exists and is an own-key plan; status active or trialing (with `resume` only trialing); "is cancelling" equals `resume`; exactly one item with quantity 1; interval, interval count 1, unit amount and tier are those of `from`; no live subscription with credits. | `S:351-380` |
| W11 | Then one update: item price `to`, quantity 1, `always_invoice`, `error_if_incomplete`; with `resume` also `cancel_at_period_end=false`, or `cancel_at=` (empty) when the cancellation was a date. → true. | `S:381-391` |
| W12 | `end_trial(customer)`: the counting subscription is trialing and not cancelling, else nothing. `trial_end=now`, `error_if_incomplete`. | `S:811-824` |
| W13 | `end_byok_plans(customer)`: every live own-key plan that holds and is not cancelling gets `cancel_at_period_end=true`. | `S:409-426` |
| W14 | `recurring_price(key, cents, name, interval)`: in-process cache by key. Else look up active prices by lookup key with the product; take one whose product is active, `usd`, same amount, same interval, count 1. Else create it with `transfer_lookup_key=true`. | `S:428-481` |
| W15 | Own-key keys: standard `rakazo_byok_<monthly or yearly>_<cents>`, others `rakazo_byok_<tier>_<monthly or yearly>_<cents>`; names `Rakazo own-key plan` and `Rakazo own-key plan (<tier name>)`. | `S:394-407` |
| W16 | `update_seats(customer, seats)`: the counting subscription must hold and be neither a credit nor an own-key plan; quantity already right → nothing; update the item with `proration_behavior=create_prorations`. | `S:786-809` |
| W17 | `cancel_customer_subscriptions(customer)`: expire open sessions first (deleted customer is fine), then DELETE every subscription that is not `canceled`. | `S:826-838` |
| W18 | For W13, W16 and W17: a write refused with `invalid_request_error` is fine when a fresh read shows that subscription gone or canceled (W16 then starts again); otherwise the error is returned. | `S:903-909` |
| W19 | `grant_balance_credit(customer, cents, reference)`: cents a whole number above 0, else `Invalid balance credit`. An existing balance entry with metadata `rakazo_reference` = reference → nothing. Else amount `−cents`, `usd`, description `Referral reward`, fixed idempotency key `rakazo-balance-<reference>`. | `S:840-863` |
| W20 | `create_portal(customer, return address)` → address. | `S:750-758` |
| E1 | `BillingEmulator`: same trait, in memory, `price` 1,000 usd monthly, addresses `https://billing.emulator.invalid/<kind>/<customer>`, ids `cus_<namespace>_<n>`, `cs_<namespace>_<n>`; unknown customer → customer-not-found error. Test helpers: `complete_checkout`, `complete_byok_checkout`, `complete_credit_checkout`, `set_status`, `pay`, `delete_customer`, `sign_webhook`. | `E:33-440` |
| E2 | Monthly credits renew when the clock passes the period end: one purchase `renewal_…` per period with the new end as expiry; a cancelling one ends. Raising the amount adds a purchase `upgrade_…` of the difference. | `E:213-236`, `E:404-430` |

## Access
None: an adapter.

## Transactions and order
Expire first, then read, then create (W3, W5, W9): only this order shows a checkout that was paid in between. W10 reads directly before it charges. Never inside a database transaction.

## Build steps
1. Write endpoints in the test stand-in, with saved answers per idempotency key (same key with other parameters → 400). 2. `stripe_prices.rs`. 3. `stripe_writes.rs`. 4. `emulator.rs`. 5. Conformance test that runs one list of cases against both the Stripe client (on the stand-in) and `BillingEmulator`.

## Acceptance tests
`stripe_writes.rs`, one per TS title: `stripe-billing.test.ts` :60, :87, :126 (table), :176, :195, :214, :232, :245, :258, :267, :342, :498 (table), :511; `stripe-credits.test.ts` :35, :59, :76, :95, :112, :123, :136, :155 (table), :233, :269, :312, :408, :638, :651, :660, :672, :677. `billing_conformance.rs`: the cases of `billing-conformance.test.ts`.
Concurrency and repeats:
1. Two `grant_balance_credit` with one reference at once → one balance entry. The same a day later, when the idempotency key is forgotten → still one (W19).
2. A 500 after the write was done: the retry carries the same key and the stand-in does it once (BIL-6 H3).
3. A session is paid between "expire" and "create" → checkout-completed error, no new session (W3, W5, W9).
4. Two `recurring_price` for one new key at once → both return a usable price.
5. A declined card in W7, W10, W12 → the plan is unchanged and the error is the "not charged" one.
Invariants with concurrency and repeats (numbers = the tests above): one write with one key or reference happens once at the provider (1, 2); two open sessions can never both be paid (3); a declined card leaves the plan as it was (5).

## Traps
- One-time credit purchases must not expire other sessions: a person can have a top-up and a plan open.
- `cancel_at` (a date) and `cancel_at_period_end` (a flag) both mean cancelling. W11 clears the one that is set.
- The price cache is keyed by the lookup key, which contains the cents; never cache by amount alone.
- W16 loops: limit it with the fresh read of W18, not with a counter.

## Open points
- TS has no limit for the loop in W16. Decision: the same; every turn needs a subscription that just ended.
