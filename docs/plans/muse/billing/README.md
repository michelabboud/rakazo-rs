# Billing, credits, usage, spending and payments

20 packages: 0 × A, 1 × B, 19 × C. Almost everything here moves money, so almost everything is C: Ari or Opus writes the numbered tests of a package before its run, and a deep review follows the run. Paths of TS files are relative to `/home/michel/projects/rakazo`.

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [BIL-1](BIL-1-journal-database-rules.md) | Verification tests for the real-schema billing journal triggers and `leases_fence_seq` | C | 350 tests | nothing (base schema from OPS-1) |
| [BIL-6](BIL-6-stripe-reads-and-webhook.md) | Stripe: transport, signed events, all reads | C | 1,300 | nothing |
| [BIL-2](BIL-2-credit-ledger.md) | Credit wallet, lots, grants, expiry | C | 1,200 | BIL-1, example area |
| [BIL-3](BIL-3-model-call-charges.md) | Hold, settle, receipt, usage record, cap | C | 900 | BIL-2 |
| [BIL-7](BIL-7-stripe-writes-and-emulator.md) | Stripe: all writes, offline emulator | C | 1,200 | BIL-6 |
| [BIL-8](BIL-8-billing-accounts.md) | Who has access, owner, trials, seats, checkout lease | C | 900 | BIL-1, 2, MTG-1 |
| [BIL-9](BIL-9-sync-webhook-referrals.md) | `BillingPg`: sync, webhook and return routes, invitations, partner sales | C | 1,400 | BIL-2, 7, 8, ORG-1 |
| [BIL-12](BIL-12-grants-and-codes.md) | Administrator grants, credit codes | C | 550 | BIL-2, 8, 9, T2 |
| [BIL-10](BIL-10-status-and-allowances.md) | Billing status, allowances, computer usage and sizes | C | 1,450 | BIL-2, 8, 9, 12, T2, ORG-1 |
| [BIL-11](BIL-11-owner-actions.md) | Nine owner actions: checkout, portal, plan changes | C | 1,150 | BIL-7, 8, 9, 10 |
| [BIL-4](BIL-4-usage-reads.md) | Usage lists, sums, breakdown; tool `read_usage` | B | 1,000 | example area, BIL-2 |
| [BIL-5](BIL-5-plan-limits.md) | Limits of a member's own model plan | C | 650 | example area, models package that opens and refreshes a sign-in |
| [BIL-13](BIL-13-run-enforcement.md) | Runs: access check, paid model call, sweep, balance audit | C | 1,250 | BIL-1, 2, 3, 8, 10, MTG-1, TOOL-3, MOD-1 |
| [BIL-14](BIL-14-computers-media-voice.md) | Gates for computers, media and hosted voice | C | 850 | BIL-3, 10, T2 |
| [BIL-15](BIL-15-spending-limit.md) | Spending limit of a member's own money | C | 750 | example area, MTG-1 |
| [BIL-16](BIL-16-payment-wallet.md) | Connecting a payment wallet | C | 1,000 | example area, MTG-1, MOD-3, ACC-1 |
| [BIL-17](BIL-17-purchases.md) | Purchases, one-time cards, job `purchase.poll` | C | 1,250 | BIL-13, 15, 16, MOD-3, TOOL-1, 2, 8 |
| [BIL-18](BIL-18-paid-requests-and-pay-clicks.md) | Paid web requests, question before a click that pays | C | 1,150 | BIL-15, 17, TOOL-1, 5, 19 |
| [BIL-19](BIL-19-paid-services.md) | Paid lookups from credits | C | 850 | BIL-2, 3, 8, 13, TOOL-1, 4, 5 |
| [BIL-20](BIL-20-operator-commands.md) | Commands on `rakazo_admin`: caps, allowances, grants, cancel, refund, backfill | C | 950 | OPS-3, BIL-3, 7–12, ORG-1; two commands: ACC-9 and ACC-22 |

Independent lines: **a** 1 → 2 → 3 · **b** 6 → 7 · **a and b join** at 8 → 9 → 12 → 10 → 11 → 20 · **c** 4, 5 at any time after their needs · **d** 15 → 17 → 18 with 16 before 17 · **e** 13 → 19 and 14 after 10.
Never at the same time: 2, 3, 8, 10, 12, 20 (`crates/db/src/billing/mod.rs`); 6, 7, 20 (`crates/adapters/src/billing/mod.rs`); 9, 10, 11, 12 (`bins/api/src/billing_pg/mod.rs`); 13, 17, 18, 19 (`bins/worker/src/main.rs` or `run_tools/mod.rs`).

## Where everything is

| Procedure, route, job, tool | Package |
|---|---|
| `accessGrants/list`, `codes`, `create`, `revoke` | BIL-12 |
| `billing/status`, `billing/refresh`, `billing/computerUsage` | BIL-10 |
| `cloudComputers/size/get`, `cloudComputers/size/set` | BIL-10 |
| `billing/checkout`, `portal`, `purchaseCredits`, `setMonthlyCredits`, `selectFunding`, `changeTier`, `switchToYearly`, `renewTrial`, `endTrial` | BIL-11 |
| `billing/claimReferral` | BIL-9 |
| `billing/redeemCreditCode` | BIL-12 |
| `usage/list`, `usage/summary`, `usage/breakdown` | BIL-4 |
| `usage/limits` | BIL-5 |
| `spendingLimit/get`, `set`, `payments` | BIL-15 |
| `paymentWallet/status`, `connect`, `disconnect` | BIL-16 |
| Web routes: billing webhook, billing return page | BIL-9 (reading the signature: BIL-6) |
| Job `purchase.poll`, sweep of lost polls | BIL-17 |
| Sweep of unfinished model charges, balance audit | BIL-13 |
| Tools `request_purchase`, `purchase_status` | BIL-17 |
| Tool `paid_request`; pay check of `browser_act`, `computer_act` | BIL-18 |
| Tool `service_call`, search source "paid services" | BIL-19 |
| Tool `read_usage` | BIL-4 |
| Access check before a run, charge of each model request | BIL-13 |
| Checks before a computer starts, media and hosted speech | BIL-14 |
| Own-key plans, seats, trials | BIL-8 (state), BIL-11 (changes), BIL-9 (seats to Stripe) |
| Operator programs `model-credit-cap`, `computer-allowance`, `admin access grant`, `admin billing …` | BIL-20 |

## What works today
In PostgreSQL mode: nothing of this scope. `bins/api/src/rpc_billing2.rs` is the in-memory router for development. Reusable parts that exist are named in each package under "Today in Rust".

## What must hold under repetition
Every package ends its tests with a line "Invariants": what parallel requests, repeated webhooks and a stopped worker must not change, and which numbered tests prove it. The five that hold for the whole area:
1. Balance = sum of the entries = sum of the journal, after every case.
2. One source (payment, call id, effect key, job, code and person) is credited or charged once, however often it arrives.
3. A hold is committed before the outside world is asked; only evidence removes it.
4. Parallel spenders together never pass the balance, the cap, the allowance or the limit.
5. An older answer of the provider never replaces a newer one.

## Handed over
| What | To |
|---|---|
| Typing a card into a page (`fill_card`, `fill_pay_token` in the page browser), detecting a pay button inside the page | tools area, TOOL-19; values and texts are in BIL-17 and BIL-18 |
| Saved cards and saved logins | secrets and tools areas |
| Image and video tools, speech procedures | PAG-16; MTG-11, 13, 14. They call BIL-14 |
| Stopping a running computer when its allowance ends | the computers area's idle loop calls BIL-14 W6 |
| Product events of billing; onboarding reward | ACC-9 (calls BIL-2 `grant_onboarding_reward`) |
| E-mails about plans and trials | ACC-22 (lifecycle e-mails) |
| Calling the seat update when members change; closing credits when an organization is deleted | organizations area (ORG-3, ORG-21) |
| Reading a call's real cost later from a model provider | models area; BIL-13 takes it as a parameter |
| The `rakazo_admin` CLI host and non-billing operator commands | OPS-3 creates `rakazo_admin`; OPS-4..8, ORG-20, ACC-25 add their commands |

## Decisions the coordinator must take
1. *Settled:* `OPS-1` (foundation) uses the real TS base schema (`0001_base.sql`), which already includes all billing journal triggers, checks, partial indexes, and `leases_fence_seq`. `BIL-1` is therefore verification tests only (no SQL migration).
2. The live payment wallet (`link`) has no package. Its wire format is inside two npm packages (the wallet's own and `mppx`), not in the repository. BIL-16 to BIL-18 work with the offline wallet; the live one needs the format first.
3. Stripe keys of a test account are needed once, before BIL-9 and BIL-11 go live, for a run against the real test mode. The emulator of BIL-7 proves our order of calls, not Stripe's answers.
4. The sweeps of BIL-13 and BIL-17 have their own loop. Once TOOL-14 (one worker leads the sweeps) is in main, they register there; the package that comes second does it.
