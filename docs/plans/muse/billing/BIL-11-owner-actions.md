# BIL-11 · What an owner can start or change: checkouts, funding, plan changes, cancellation

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-7, BIL-8, BIL-9, BIL-10 |
| Grade | **C** charges cards. Tests 1–16 exist before the run |
| Size | 9 procedures · about 1,150 new lines |
| Files you may create or edit | new `bins/api/src/billing_pg/{checkout,funding,plan_changes,monthly_credits,cancel}.rs`; `bins/api/src/billing_pg/mod.rs` (module lines, routes); new `bins/api/tests/pg_billing_checkout.rs`, `bins/api/tests/pg_billing_plans.rs`, `bins/api/tests/pg_billing_trials.rs` |
| Shared lines | `pg_procedures.rs`: `billing/checkout`, `billing/selectFunding`, `billing/purchaseCredits`, `billing/setMonthlyCredits`, `billing/portal`, `billing/endTrial`, `billing/switchToYearly`, `billing/changeTier`, `billing/renewTrial` |

## Scope
The nine procedures that only an owner may call, and two functions for the deletion of organizations and accounts: `cancel_organization_subscriptions(org, expected_customer?)`, `cancel_for_deleted_user(user)`.

Not here: calling the two functions (organizations and account areas); the refund command (BIL-20).

## Today in Rust
`rpc_billing2.rs` imitates these actions in memory. Reuse from earlier packages: `with_checkout_lease`, `under_lease` and the trial functions (BIL-8); `BillingPg::sync` (BIL-9); status (BIL-10); `is_request_amount`, `is_held_amount` semantics from the contract amounts.

## Tables
`billing_accounts`, `model_credit_accounts` (`mode`, `pendingCreditCheckout`), `user` trial columns, `spaces.deletingAt`. All writes go through BIL-8 except the mode.

## Behaviour
TS: `B` = `apps/api/src/billing/billing.ts`, `Y` = `apps/api/src/billing/byok-plan-changes.ts`, `T` = `apps/api/src/billing/byok-terms.ts`, `N` = `apps/api/src/billing/monthly-credits.ts`.

### Common
| Id | Rule | TS file:line |
|---|---|---|
| M1 | Every action: BIL-8 O3; no organization or not an owner → `FORBIDDEN`; the default space has `deletingAt` → `CONFLICT` `Organization is being deleted`. | `B:207-231` |
| M2 | The billing account is created when missing: first a provider customer with the caller's e-mail, then BIL-8 C1. The stored one wins. | `B:457-459`, `B:513-521` |
| M3 | `with_live_customer(call)`: when the provider says the customer no longer exists: create one, BIL-8 C2, run the call again once with the customer that is now stored. | `B:462-478` |
| M4 | `open_checkout(call)`: under the checkout lease check the deletion of M1 again, then M3. When the lease was lost after the session was made: expire that session, up to 3 attempts, then the busy error. The answer is `{url}`. | `B:481-507` |
| M5 | Return addresses: success = `<web origin>/api/v1/billing/return`, with `?client=<client>` when `client` (`mobile` or `exact`) is given. Cancel = the same with a client, else `<web origin>/app`; for `purchaseCredits` `<web origin>/app?billing=canceled`. | `B:184-187`, `B:565-566`, `B:648-649`, `B:898-899` |

### Checkouts
| Id | Rule | TS file:line |
|---|---|---|
| K1 | Own-key checkout (tier default standard, interval default month): a tier without price, or a provider that cannot → `NOT_FOUND`. | `B:523-531` |
| K2 | Under the lease, in this order: expire all open sessions; `sync`; in one `under_lease` transaction release the organization's trial holds and, when a trial is available (BIL-10 S8, read before the lease), reserve it. An error in the first two steps keeps the earlier hold. | `B:539-556` |
| K3 | Create the session, with trial days (BIL-9 F9) only when a hold was made. It failed → release exactly this hold, except when the error is "checkout already completed". It succeeded → extend the hold; an error there is returned and the hold stays. | `B:557-578` |
| K4 | "Checkout already completed" anywhere → `sync`, then `CONFLICT` `Manage your existing subscription in Billing`. | `B:588-592` |
| K5 | `billing/checkout {client?, interval?, tier?}` with model credits: K1–K4. Without: a stored account is synced first; access → `CONFLICT` `Already subscribed`; portal state → `CONFLICT` `Resume the subscription in billing`; else a seat checkout with BIL-8 O5 seats, trial days only when never subscribed and no owner had one; already completed → sync and `Already subscribed`. | `B:867-907` |
| P1 | `billing/purchaseCredits {amountCents, monthly, client?}`: amount one that is sold now; no model credits → `NOT_FOUND`; no managed model → `PRECONDITION_FAILED`, before anything else is read or written. Then M2, the credit account, M4. Afterwards set `pendingCreditCheckout`. Completed elsewhere → K4's text, without a sync. | `B:637-671` |

### Funding and plan changes
| Id | Rule | TS file:line |
|---|---|---|
| F1 | `billing/selectFunding {funding, client?, interval?, tier?, surface?, appVersion?}`: for `credits` first BIL-2 E3. For `byok` with a monthly credit amount that is not cancelling and whose status is neither `canceled` nor `incomplete_expired` → `CONFLICT` `Cancel monthly credits in Billing before switching to your API key.` | `B:606-620` |
| F2 | `byok` without access in that mode (BIL-8 A2) → nothing is changed; the answer is `{ok:true, url}` of K1. Else set the mode: `byok`; or `credits` when the balance is above 0, NULL when not; `pendingCreditCheckout` false → `{ok:true}`. | `B:621-635` |
| N1 | `billing/setMonthlyCredits {amountCents, expectedAmountCents?}`: no model credits → `NOT_FOUND`; the provider cannot → `NOT_FOUND` `Monthly credits are unavailable.`. Under the lease M1 again; another organization now → `FORBIDDEN` `This Space changed organizations. Open billing again.`; no account → `NOT_FOUND` `No billing account.` | `B:673-680`, `N:21-30` |
| N2 | With an expected amount: `sync`, read again, different → `CONFLICT` `Your monthly credits changed. Check the current amount and try again.` Then change, `sync`, `{ok:true}`. "No monthly credit subscription" → `sync`, `CONFLICT` with that text. | `N:32-50` |
| Y1 | `switchToYearly`, `changeTier`, `renewTrial`: the provider cannot → `NOT_FOUND` `Own-key plan changes are unavailable.` Under the lease M1 again (text of N1); no account → `NOT_FOUND` `No billing account`; `sync`; read again. | `Y:31-42` |
| Y2 | Conflict text: with a quote `Your plan changed. Review it and try again.`, without `No own-key plan to change`. Conflict when: no subscription id, no subscribed own-key price (BIL-10 S5), a monthly credit amount, `cancelAtPeriodEnd` differs from "renew", or the status is not `trialing` (renew) / not `active` or `trialing` (others). | `Y:43-58` |
| Y3 | Target: yearly = same tier, only from monthly and only when 12 × the paid price is above the yearly price. Tier = another tier with a price at the same interval. Renew = the plan itself with its own price when nothing differs, else the price of the chosen one. No target → conflict. | `T:80-106`, `Y:65-66` |
| Y4 | The quote must equal tier, interval, state, current price and next price. Else conflict. | `Y:67-75` |
| Y5 | A smaller computer allowance: used micros above the new allowance → `CONFLICT` `This month's computer use is more than the smaller plan includes`. | `Y:77-86` |
| Y6 | Change with customer, subscription id, from, to; then `sync`; "not changed" → conflict. Answer: the status. | `Y:87-93`, `apps/api/src/routes/account.ts:228-242` |
| E1 | `billing/endTrial`: the provider cannot → `NOT_FOUND`; no account → `NOT_FOUND` `No billing account`; end, `sync`, status. `billing/portal {client?}`: no account → the same text; M3; return address = M5's cancel address. | `B:909-929`, `apps/api/src/routes/account.ts:220-227` |
| E2 | A card that was not charged → `PAYMENT_REQUIRED` (402) with `The card was not charged`. | `apps/api/src/billing/billing.test.ts:68`, BIL-6 T3 |

### Cancellation
| Id | Rule | TS file:line |
|---|---|---|
| X1 | Under the lease read the account. An expected customer that is not the stored one → `CONFLICT` `The billing account changed. Preview the cancellation again.` No account → nothing. | `B:437-448` |
| X2 | Cancel all subscriptions at the provider, `sync`, then release the trial holds in an `under_lease` transaction. An error leaves the holds. | `B:449-454` |
| X3 | `cancel_for_deleted_user`: the accounts of organizations the user owns that go with the account (the account area passes their ids). | `B:982-991` |

## Access
M1 everywhere. The caller never sends an organization or customer id. Y1 and N1 check the right again after waiting for the lease.

## Transactions and order
The lease is held over the provider calls; a database transaction never is. No connection is kept while waiting for the provider. Lock order as in BIL-8.

## Build steps
1. `checkout.rs`: M1–M5, K5 without model credits. 2. K1–K4. 3. `funding.rs`: P1, F1, F2. 4. `monthly_credits.rs`. 5. `plan_changes.rs`. 6. `cancel.rs`. 7. Mount.

## Acceptance tests
`BillingEmulator` plus a wrapper that can pause, fail or count each call.

`pg_billing_checkout.rs` (concurrency first): 1. Two monthly checkouts of one organization at once → one payable session; the pool with two connections does not block (`billing-checkout.postgres.test.ts:82`). 2. Deletion is claimed while a checkout opens, for each kind of checkout → refused (:249). 3. Cancellation and checkout at once → no payable session is left (:268, :337). 4. Lease lapsed and taken over → the late session is expired, busy error (:318). 5. Customer deleted at the provider, two calls at once → one new customer stored (M3). 6. First checkout from two callers → one stored customer (M2).
`pg_billing_trials.rs`: 7. One owner, two organizations, both checkouts at once → one with trial days. 8. All cases of `byok-trial-owner.postgres.test.ts:98-681`.
`pg_billing_plans.rs`: 9. `model-credits.postgres.test.ts:50-179`, `byok-plan.postgres.test.ts:152-539`, `billing.postgres.test.ts:98-323`. 10. `switchToYearly` with the same quote five times at once → one change, one charge, the others conflict (Y2, Y4). 11. `changeTier` up and down at once → one wins, the other conflicts. 12. `setMonthlyCredits` twice with the same expected amount → one change (N2). 13. The answer to a change is lost (the provider did it, the client got an error) → the next call sees the new plan after `sync` and does not charge again. 14. The paid event arrives five times while `purchaseCredits` is still finishing → credits once, `pendingCreditCheckout` consistent with BIL-9 S2.
15. Member, guest in another's space, former owner, signed out, billing off: each of the nine procedures. 16. Every amount that is not sold, every unknown tier → validation answer. 17. Restart in the middle of K3 → the hold stays until it expires, another organization gets no trial.
Invariants with concurrency and repeats (numbers = the tests above): one payable session for an organization (1–4); one change and one charge for one quote, also when the answer was lost (10–13); one trial (7); a paid event during the call credits once (14).

## Traps
- `trial available` is read before the lease and the reservation decides; do not move the check.
- K4 and P1 differ: only K4 syncs.
- `selectFunding` with `byok` must not change the mode before the plan is paid.
- `No billing account` and `No billing account.` are two texts (Y1/E1 and N1).
- Never send a provider error text to the caller, except the fixed texts above.

## Open points
- `surface` and `appVersion` of `selectFunding` only feed analytics (`account.ts:176-190`). Accept and ignore them.
