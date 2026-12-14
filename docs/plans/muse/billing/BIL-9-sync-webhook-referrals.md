# BIL-9 · Keeping a subscription in step: sync, the provider's events, the return page, referrals, partner sales

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-2, BIL-7, BIL-8; ORG-1 (`change_signals`) |
| Grade | **C** money, a public route with signed input. Tests 1–16 exist before the run |
| Size | 1 procedure · 2 web routes · about 1,400 new lines |
| Files you may create or edit | new `bins/api/src/billing_pg/{mod,provider,sync,referrals,partner_sales,routes,events}.rs`; new `crates/db/src/billing/{referrals,partner_sales,deployment}.rs`; `crates/db/src/billing/mod.rs` (module lines); new `crates/adapters/src/billing/partner_program.rs`; `crates/adapters/src/billing/mod.rs` (module line); new `bins/api/tests/pg_billing_sync.rs`, `bins/api/tests/pg_billing_webhook.rs`, `bins/api/tests/pg_referrals.rs`, `bins/api/tests/pg_partner_sales.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod billing_pg;` · `app.rs`, PostgreSQL branch: build `BillingPg` once, merge `billing_pg::router(state)` before the in-memory billing router, merge `billing_pg::public_routes(state)` outside the session guard · `pg_procedures.rs`: `billing/claimReferral` |

## Scope
The service `BillingPg` that all later billing packages share: which provider runs, `sync(customer)`, seat counts, the two public routes, invitation codes and their reward, reports to the partner program. Procedure: `billing/claimReferral`.

Not here: `billing/status` and `billing/refresh` (BIL-10), checkouts and plan changes (BIL-11), credit codes (BIL-12). Calling `sync_seats` when members change: organizations area. Sending the plan-start e-mails: account area.

## Today in Rust
`rpc_billing2.rs` answers from memory. No route `/api/v1/billing/*` exists. `rakazo_contracts::billing` has `MOBILE_BILLING_CALLBACK_URL`, `EXACT_BILLING_CALLBACK_URL`, `INVITED_TRIAL_WEEKS`, `byok_tier_terms`. The loopback check exists privately in `crates/adapters/src/mailer.rs:1314`; copy the rule, do not edit that file.

## Tables
- `deployment_settings`: `id` (`'default'`), `modelCreditsEnabled`, `updatedAt` if present.
- `referral_codes`: `code` PK, `organizationId` unique, `createdAt`. `referrals`: `organizationId` PK (the invited one), `referrerOrganizationId`, `cardFingerprint` unique, `outcome`, `rewardedAt`.
- `partner_sales`: `invoiceId` PK, `customerId`, `invoiceCreatedAt`, `createdAt`, `reportedAt`, `refundedAt`. It stays when the organization goes.
- `user.signupPartnerClickId`, `user.pendingCreditsConnect`, `organization.createdAt`, `member`.

## Behaviour
TS: `B` = `apps/api/src/billing/billing.ts`, `W` = `apps/api/src/billing/billing-webhook.ts`, `R` = `apps/api/src/billing/referrals.ts`, `P` = `apps/api/src/billing/partner-sales.ts`, `A` = `apps/api/src/app.ts`.

### Start-up
| Id | Rule | TS file:line |
|---|---|---|
| U1 | Stripe when one of `STRIPE_SECRET_KEY`, `STRIPE_WEBHOOK_SECRET`, `STRIPE_PRICE_ID` is set (trimmed, not empty). Then key and webhook secret are required: `Stripe billing is partially configured; set <names joined by ", ">` stops the start. | `packages/adapters/src/providers/billing/stripe/stripe-billing.ts:1210-1231` |
| U2 | Else the emulator with model credits when `BILLING_EMULATOR=true` and `NODE_ENV` is not `production`. The API address must be loopback, else the start stops with `BILLING_EMULATOR requires API_HOST to be a loopback host`. | `A:366-376`, `apps/api/src/env.ts:446` |
| U3 | Neither: billing is off. Every procedure of BIL-9 to BIL-11 and `redeemCreditCode` then answers `NOT_FOUND` `Billing is not enabled`, and the two routes are not mounted. | `apps/api/src/routes/account.ts:976-979`, `A:899-905` |
| U4 | At each start: upsert `deployment_settings` `default` with `modelCreditsEnabled` = the provider's model-credit capability, false when billing is off. | `A:403-411` |

### Sync
| Id | Rule | TS file:line |
|---|---|---|
| S1 | `pull(customer)`, part one, only with model credits and a stored account: BIL-2 P10 with the provider's purchases. | `B:250-257` |
| S2 | Then, when the balance is above 0: mode NULL becomes `credits` and `pendingCreditCheckout` false. When P10 added something: the same for accounts with `pendingCreditCheckout = true`, whatever their mode. | `B:258-268` |
| S3 | Read the stored account as `previous`. Take the snapshot under BIL-8 Y1–Y4. Nothing stored → one warning with the customer id, stop, no error. | `B:276-286` |
| S4 | "Started" = the new status gives access and (the subscription id differs from `previous` or `previous` was `incomplete`). Then hand the plan-start notices to the hook `BillingEvents` (S8). | `apps/api/src/billing/byok-terms.ts:42-48`, `B:298-303` |
| S5 | Status gives access → settle the referral (F4) with the card fingerprint. | `B:304-305` |
| S6 | Own-key plan with access and another subscription id than `previous`: set mode `byok`, `pendingCreditCheckout` false, but only while the stored account still has this subscription id (in the same statement). | `B:307-320` |
| S7 | Status gives access and monthly credits are held → `end_byok_plans(customer)`. Also when the standard tier has no price, and an own-key plan is not cancelling. | `B:321-331` |
| S8 | Trait `BillingEvents` with `plan_started`, `plan_changed`, `cancellation_feedback`, `credits_connected`; the default does nothing. A failure is logged and never stops a sync. | `B:288-303`, `B:334-431` |
| S9 | `reconcile_seats(org or customer)`: only a stored subscription that "holds" (BIL-6 R3), without a credit amount and without an own-key price. Seats (BIL-8 O5) equal → nothing. Else `update_seats`, then `pull` again. | `B:238-248` |
| S10 | `sync` for events: pull, then S9, both errors returned. `sync` inside other actions: an error of S9 is only logged. `sync_for_actor`: the organization of BIL-8 O3, no account → nothing. `sync_seats(org)`: S9. | `B:233-236`, `B:946-965` |

### Routes
| Id | Rule | TS file:line |
|---|---|---|
| W1 | `POST /api/v1/billing/webhook`, no session. Body at most 512 KiB → 413 `{"error":"Payload too large"}`. | `W:10-11`, `W:23-25` |
| W2 | The provider checks the signature over the raw bytes: not authentic → 400 `{"error":"Invalid signature"}`; an event nobody needs → 200 `{"ok":true}`. | `W:26-28` |
| W3 | Customer = the event's, or that of its payment. None → `{"ok":true}`. Else S10. An error → log, 500 `{"error":"Sync failed"}` so the provider delivers again. | `W:29-41` |
| W4 | Then partner sales (P1–P7). Error → log, 500 `{"error":"Partner program sync failed"}`. Else `{"ok":true}`. | `W:42-50` |
| W5 | `GET /api/v1/billing/return`, all answers 303: `client=mobile` → `rakazo://billing`; `client=exact` → `rakazo-exact://billing-checkout`; no session → the web origin; else `sync_for_actor` (error only logged) → `<web origin>/app`. | `W:53-67` |

### Referrals
| Id | Rule | TS file:line |
|---|---|---|
| F1 | On only when the standard tier has a monthly price and the provider can grant account credit. Off: claim does nothing, status gives `null`. Reward = that price (1,500 cents). | `R:32-33` |
| F2 | `code_for(org)`: the stored code, else a new one: 8 characters from `abcdefghjkmnpqrstuvwxyz23456789`, from the system's random source. A unique violation → read again, try again. | `R:17-18`, `R:35-49`, `R:186-191` |
| F3 | `billing/claimReferral {code 1–64}` → always `{ok:true}`. Only an owner's claim counts. Nothing is written when: the code is unknown, it is the own organization's, the organization has `subscribedAt`, or the caller is a member of the code's organization. Else insert once; an existing row stays. | `R:105-122`, `B:967-970` |
| F4 | `settle(org, fingerprint)`: no fingerprint, no row or `rewardedAt` set → nothing. Without a saved outcome: read the referrer's current card from the provider and choose: same card → `declined`; referrer's mode `credits` → `credits`; referrer's status gives access or needs the portal → `balance`; else `free_period`. | `R:129-163` |
| F5 | Save the outcome only where it is NULL, with the fingerprint. The fingerprint is already used by another row → save `declined` without it. Use what is stored afterwards. | `R:52-66` |
| F6 | `free_period`: in one transaction set `rewardedAt` where NULL; only when that changed a row, extend the referrer by 30 days (BIL-8 T6). | `R:68-82` |
| F7 | `credits`: BIL-2 P1 for the referrer with id `referral_<org>` and the reward. `balance`: `grant_balance_credit(customer, cents, "referral_<org>")`. Then set `rewardedAt` where NULL. | `R:164-178` |
| F8 | Any error in settling is logged and does not fail the sync; the next sync finishes it with the saved outcome. | `R:179-181` |
| F9 | `invited(org)`: a row without outcome. Trial length: 14 days when invited, else 7. | `R:98-102`, `B:509-511` |

### Partner program
| Id | Rule | TS file:line |
|---|---|---|
| P1 | Only with `DUB_API_KEY`. The founder: a member who is an owner (BIL-8 O1), came with a partner click, and joined less than 60 s after the organization was created. | `P:29-47` |
| P2 | Read plan payments since the earlier of: the organization's creation (only with a founder) and the oldest `invoiceCreatedAt` of this customer's sales without `refundedAt`. Neither → nothing to do. A customer the provider no longer knows → done. | `P:48-64` |
| P3 | With a founder: each reversed payment without an open sale is inserted as already withdrawn, existing rows stay. | `P:67-85` |
| P4 | Each open sale whose payment is reversed: withdraw. `not_found` younger than 24 h (from `reportedAt`, else `createdAt`) → an error for this sale; older → a warning, stays open. `already_paid` → an error log line, and it is closed. Set `refundedAt`. Each sale on its own. | `P:86-114` |
| P5 | Then, with a founder, report each payment that is not reversed, above 0 and not yet reported: insert the row if missing; set `reportedAt` where both dates are NULL; only then send. The send failed → set `reportedAt` back to NULL where not refunded. A failed report is only logged. | `P:121-168` |
| P6 | At the end any error of P4 makes the whole call fail. | `P:116-117` |
| P7 | Requests: base `https://api.dub.co`, bearer key, 5 s. Sale: `POST /track/sale` `{customerExternalId, amount, currency, eventName:"Invoice paid", paymentProcessor:"stripe", invoiceId}`. Withdraw: `GET /commissions?invoiceId=`; empty → `not_found`; states `refunded`, `canceled`, `duplicate`, `fraud` are skipped; `paid` → result `already_paid`; others `PATCH /commissions/<id>` `{status:"refunded"}`. | `packages/adapters/src/providers/partner-program/dub/dub-partner-program.ts:5-72` |

## Access
Webhook: the signature is the only proof; the event names a customer, every fact is read again from the provider. Return: any session, also of a guest (own organization). Claim: any member, effective only for owners. No answer tells a caller whether a code exists.

## Transactions and order
S1 → S3 → S4 → S5 → S6 → S7 → S9. No provider call inside a transaction. Two syncs of one customer may run at once; the database conditions decide, no lock.

## Build steps
1. `provider.rs` U1–U4. 2. `sync.rs`. 3. `routes.rs`. 4. `referrals`. 5. `partner_program.rs`, `partner_sales`. 6. Mount. The state is `BillingPg { pool, provider, web_origin, referrals, partner, events }`, cheap to clone.

## Acceptance tests
Provider: `BillingEmulator` (BIL-7); partner program: a recording stand-in.

`pg_billing_webhook.rs`: 1. The twelve cases of `billing-webhook.test.ts:50-149` (W1–W5). 2. The same paid event delivered eight times at once → one purchase entry, balance once, one referral reward (S1, F6, F7). 3. Events out of order: an older snapshot finishing last changes nothing (S3). 4. Sync fails once → 500; the next delivery completes (W3).
`pg_billing_sync.rs`: 5. Two syncs at once when an own-key plan starts → mode `byok`; a newer subscription stored meanwhile is not overruled (S6). 6. First credits set the mode; an explicit own-key choice stays when a later monthly grant arrives (S2). 7. Credits started → own-key plan set to end once (S7). 8. A missed member change is corrected by the next event; guests do not count; own-key and credit plans never change seats (S9). 9. Emulator on a non-loopback address, half a Stripe configuration → the two exact texts (U1, U2). 10. U3 and U4 with a restart from on to off.
`pg_referrals.rs`: 11. The twelve cases of `referrals.postgres.test.ts:63-268`. 12. Two friends settling at once → 60 days; one friend settled by five syncs at once → 30 days (F6). 13. Two friends with one card at once → one reward, one `declined` (F5). 14. Stop between the saved outcome and the grant, the referrer changes funding, sync again → the saved outcome (F8).
`pg_partner_sales.rs`: 15. The eighteen cases of `partner-sales.postgres.test.ts:79-390`. 16. Two events at once → one send (P5).
17. Signed-out `claimReferral` → 401; a member who is no owner → `{ok:true}` and no row.
Invariants with concurrency and repeats (numbers = the tests above): a paid event delivered many times gives credits and reward once (2, 12, 13); events in the wrong order end in the state the provider reports (3, 5); a sale is reported once (16).

## Traps
- S6 checks the stored subscription in the same `UPDATE … WHERE EXISTS`; reading first is not enough.
- `pull` runs again inside S9; do not call S9 from there.
- A 2xx answer ends delivery. Every error before the answer must be a 500.
- Log the customer id, never the event body or the card fingerprint.

## Open points
- Product analytics does not exist in Rust. S8 gives the hook; the account area connects it or drops the events.
- The free-days reward counts as used trial for the referrer (BIL-8 T6). This is the TS rule.
