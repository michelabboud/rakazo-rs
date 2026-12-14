# BIL-10 · What an organization may use: allowances, the billing status, computer sizes

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-2, BIL-8, BIL-9, BIL-12; T2 (computers), ORG-1 (`change_signals`) |
| Grade | **C** every limit on paid work reads this. Tests 1–10 exist before the run |
| Size | 5 procedures · about 1,450 new lines |
| Files you may create or edit | new `crates/db/src/billing/{allowance,allowance_period,media_balance,computer_sizes}.rs`; `crates/db/src/billing/mod.rs` (module lines); new `bins/api/src/billing_pg/{status,terms,computer_usage,computer_sizes}.rs`; `bins/api/src/billing_pg/mod.rs` (module lines, routes); `crates/contracts/src/billing.rs` (two additions, step 1); new `crates/db/tests/pg_allowances.rs`, `bins/api/tests/pg_billing_status.rs`, `bins/api/tests/pg_computer_sizes.rs` |
| Shared lines | `bins/api/src/rpc_computer2.rs`: on the PostgreSQL router remove the two lines for `cloudComputers/size/get` and `set` (:3636-3641) · `pg_procedures.rs`: `billing/status`, `billing/refresh`, `billing/computerUsage`, `cloudComputers/size/get`, `cloudComputers/size/set` |

## Scope
The monthly allowances for computers, speech and media; `billing/status`, `billing/refresh`, `billing/computerUsage`, `cloudComputers/size/get` and `set`; the lightweight `model_funding_access` that `me` and `bootstrap` use.

Not here: stopping paid work when an allowance is used (BIL-14); writing `computer_runs` (T2, `rpc_computer2/pg_usage.rs`); the media prices of a deployment (tools area, passed in as an option).

## Today in Rust
- `rpc_billing2.rs:1496` `byok_tier_offers` and `rakazo_contracts::billing::{sandbox_allowance_hours, byok_tier_terms, byok_tier_price_cents}`: reuse the contract functions, write the offers new in `terms.rs`.
- `crates/adapters/src/computer_providers.rs`: `SandboxKindCapabilities { runs_on_user_machine, sized_usage, … }`, `descriptor(kind)`. `crates/adapters/src/computers.rs:535` `bills_while_running(kind)`.
- Contract constants `SANDBOX_HOURLY_COST_MICROS` (200,000), `TRIAL_SANDBOX_ALLOWANCE_CENTS`, `CREDITS_SANDBOX_ALLOWANCE_PERCENT`, `SPEECH_ALLOWANCE_PERCENT`, `MEDIA_ALLOWANCE_CENTS` exist.

## Tables
Read: those of BIL-8; `access_grants` (`organizationId`, `appliedAt`, `creditCents`); `computer_allowance_grants` (`organizationId`, `amountCents`, `createdAt`; row-level security); `computer_runs` (`computerId`, `spaceId`, `kind`, `size`, `ownConnection`, `startedAt`, `endedAt`; row-level security); `media_charges` (`organizationId`, `amountMicros`, `createdAt`, `source`; row-level security); `external_effects`; `deployment_settings.modelCreditsEnabled`. Write: `user.computerSize`, `spaces.computerSize` (nullable), `computers.size`.

## Behaviour
TS: `S` = `packages/db/src/billing/sandbox-allowance.ts`, `X` = `packages/adapters/src/computers/sandbox/sandbox-allowance.ts`, `B` = `apps/api/src/billing/billing.ts`, `T` = `apps/api/src/billing/byok-terms.ts`, `C` = `apps/api/src/billing/computer-usage.ts`. "Access", "portal" and "free tier" are BIL-8 A1 and A3.

### Plans
| Id | Rule | TS file:line |
|---|---|---|
| A1 | Model credits off in `deployment_settings` → every plan function returns "no limit". | `S:72`, `S:217`, `S:275` |
| A2 | Own-key tier: none unless the mode is `byok` or the status gives access and there is an own-key price. Then the stored tier when the status gives access and the tier is known, else `standard`. | `S:23-33` |
| A3 | Period: the status gives access and `currentPeriodStartsAt` ≤ now → it begins there; with interval `year` at the latest monthly anniversary of that start. Else at the first of the month, UTC. | `S:157-180` |
| A4 | Monthly anniversary: always counted from the original start; a day that the month lacks becomes its last day (31 January → 28 February → 31 March). | `S:420-444` |
| A5 | Computer limit in cents: status `trialing` → 100, or 0 when cancelling; else the tier's allowance (free tier first, then A2); else 20 % of the monthly credit amount, rounded down. Plus the operator's grants since the period began. | `S:74-79`, `S:109-118`, `S:287-299` |
| A6 | Not trialing, no tier, no monthly credits, but applied administrator grants with credits: limit = 20 % of their sum + operator grants since the later of the first grant and the last paid period (A4 for a yearly plan, with its end when it has passed). Since = first grant. No renewal. | `S:79-108`, `S:141-154` |
| A7 | Renewal time: with a running period the next anniversary (yearly) or the period end; else the first of next month. `null` when: base 0, neither tier nor access, trialing, not after now, a free tier ends by then, or with access: the period end has passed or the plan is cancelling. | `S:119-138` |
| A8 | Speech in micros: 20 % of the plan's monthly price: free tier's price; 0 without access, after the period end, or for a cancelling trial; trial → the standard price; tier → its price; else the monthly credit amount. When that is 0 and not trialing: A6's grant sum, since the first grant. | `S:188-240` |
| A9 | Media: 100 cents when paid (access, period not ended, not trialing, tier or credits) or with a free tier, else 0; `trial` flag. Used = `media_charges` since the period began + generations still running: effect kind of media jobs in spaces of the organization, `generate_video` in `media_pending` or `media_polling` younger than the poll deadline, `generate_image` in `media_submitting` younger than 10 minutes, each without a charge `media:<id>` yet. | `S:247-285`, `packages/adapters/src/media/media-queued.ts:19-73`, `packages/adapters/src/media/media-usage.ts:23-35` |
| A10 | Computer use: for all spaces of the organization, the part of each run between since and now; an open run counts up to now. Grouped by kind, size, own connection (and computer). Seconds / 3600. | `S:457-497` |
| A11 | Price of an hour: 0 for the owner's own connection, a kind on the user's machine, or one that does not bill while running; a known size → 50,000 / 100,000 / 200,000 micros (standard, large, xlarge); no size → 200,000. Used = rounded sum. | `X:14-49`, `packages/contracts/src/billing/billing.ts:17-22` |
| A12 | Hours left: max(0, limit − used) / hour price; from 1 hour whole hours rounded down, below in tenths rounded down. The shown hour is 50,000 micros when the deployment's provider has sizes, else 200,000. | `X:24-29`, `X:51-58` |

### `billing/status {referralCode?: 1–64}`
| Id | Rule | TS file:line |
|---|---|---|
| S1 | A code is claimed first (BIL-9 F3); an error there fails the call. Then BIL-8 O3; no organization → `FORBIDDEN`. An owner's pending grants are applied (BIL-12 P1); an error is only logged. | `apps/api/src/routes/account.ts:203-208`, `B:719-725` |
| S2 | `access` = BIL-8 A2 with the balance of BIL-2 L2. `funding`: `byok`; else `credits` when the balance is above 0 or the mode is `credits`; else `null`. `balanceUsd` = micros / 1,000,000. | `B:756`, `B:764-773` |
| S3 | `planUsage` only with mode `credits`, a monthly amount and access, from BIL-2 L3, with `extraUsd`. | `B:774-784` |
| S4 | `canChangeMonthlyCredits`, `canChangeByokPlan` + `canRenewByokTrial`, `canEndTrial`: `true` for an owner when the provider can, else absent. `canManage` = owner. `creditPurchasesEnabled` = the deployment has a managed model. | `B:785-786`, `B:795-803` |
| S5 | Subscribed price: own-key price with access or portal state; unknown tier → standard; interval `year` or month. `byokTier` = free tier, else subscribed, else standard. `byokPriceCents` = free tier's monthly price, else subscribed price, else standard's; `null` when standard has no price. `byokInterval` `month` with a free tier. `byokAnnualPriceCents` = the tier's yearly price. | `T:51-58`, `B:759-760`, `B:787-794` |
| S6 | `byokTiers`: all tiers with a price: tier, name, both prices, `computerSize`, `computerHours`, and `computerSizeChoice: true` when the provider has sizes. | `T:61-78`, `B:762`, `B:800` |
| S7 | `byokFreeUntil` only with mode `byok`, a standard price, no access and no portal state, and while it lies ahead. `freePeriodEnded: true` when there is no access, never subscribed, and a free period lies in the past. | `B:748-758`, `B:765`, `B:801` |
| S8 | `trialAvailable` = no owner had an own-key trial, no `subscribedAt`, no `byokFreeUntil`. `trialDays` = BIL-9 F9. | `T:17-23`, `B:804-807` |
| S9 | `state` (none → `none`), `price` = the monthly credit amount in usd per month or `null`, `seats` = 1, dates, `cancelAtPeriodEnd`, `hasCustomer`. | `B:808-821` |
| S10 | `computerHoursLeft` from A12 (`null` without limit), `standardComputerHours` with sizes, `computerHoursResetAt` from A7. | `B:822-829` |
| S11 | `media` only when hosted media is sold at a price of at most 100 cents and the limit is above 0: cents left rounded down, not below 0, and the limit. | `B:727-740`, `B:830-839` |
| S12 | `referral` for an owner: `{url: <web origin>/sign-up?ref=<code>, rewards}`; else `null`. | `apps/api/src/billing/referrals.ts:86-95` |
| S13 | A provider without model credits answers the shorter form: access by status only, the provider's price cached for one hour (an error → `null`, logged), stored seats or the count, trial by the rule for the seat plan (BIL-8 T1 `managed`). | `B:195-205`, `B:843-864` |
| S14 | `billing/refresh`: BIL-9 `sync_for_actor`, then the status. | `apps/api/src/routes/account.ts:212-216` |
| S15 | `model_funding_access(actor)`: model credits off → both false. `creditsAvailable` = funding `credits` or balance above 0; `creditPurchasesEnabled` as S4. An owner's grants are applied as in S1. | `B:697-717` |

### Computers
| Id | Rule | TS file:line |
|---|---|---|
| C1 | `billing/computerUsage`: not an owner → `FORBIDDEN`. Off or without limit → `{computers:[], otherHours:0}`. Hours per computer = used micros / shown hour (A12). Computers of the current space by name: team → `botName: null`; else the bot that owns it, or the oldest active bot. Sorted by hours, most first. The rest is summed in `otherHours`. | `C:249-299`, `B:682-687` |
| C2 | Allowed sizes: up to the size of the free tier or A2's tier; no tier → only standard. A chosen size above that runs at the largest allowed; unknown text = standard. | `S:345-360` |
| C3 | Chosen size of one computer: its own when not `standard`, else its space's, else its owner's, else standard. | `S:366-373` |
| C4 | Sizes exist only with model credits and a provider kind with `sized_usage`. Without: `get` → `null`, `set` → `NOT_FOUND` `Computer size settings are unavailable`. | `C:202-233`, `B:191-192` |
| C5 | `get {scope:"account"}`: computers with such a kind that the person owns, in spaces they still belong to; none → `null`. `available` = the longest list among those organizations. `get {scope:"space"}`: the space's computers; none → `null`; `canManage` = owner. | `C:64-149` |
| C6 | A computer that kept its own size shows that (the largest of them), and `savedSize` is `null`. For the account only computers in spaces without a size count. The account always shows a size, standard when none. | `C:49-62`, `C:86-91`, `C:114-121` |
| C7 | `set account`: size `null` → `BAD_REQUEST` `Choose a computer size`; none to size → `NOT_FOUND` `No computer to size`; not available → `BAD_REQUEST` `Your plan does not include this computer size`. One transaction: save it, set the covered computers of spaces without a size back to `standard`. | `C:151-174`, `C:230-233` |
| C8 | `set space`: owner only, organization not being deleted (BIL-11 M1). Size `null` clears it. Not allowed → text of C7. Missing space → `NOT_FOUND` `Space not found`. Same transaction: the space's computers back to `standard`. | `C:176-196`, `C:242-243` |
| C9 | After `set`: organization signal (ORG-1 S2) for each organization concerned; for the account also to the person. Answer `{ok:true}`. | `C:233-245` |

## Access
Status: every member; a guest sees their own organization. Computer usage and the space size: owners. The account size: the person. Tables marked row-level security are read in the system context with the organization id in the `WHERE`.

## Transactions and order
S2–S12 are reads without a common transaction, in parallel where possible. C7 and C8 are one transaction each. No provider call except the price of S13 and the sync of S14.

## Build steps
1. Contract: `SANDBOX_SIZE_HOURLY_COST_MICROS` and `computer_sizes_up_to`. 2. `allowance_period.rs` (pure). 3. `allowance.rs`, `media_balance.rs`. 4. `terms.rs`, `status.rs`. 5. Usage and sizes. 6. Mount.

## Acceptance tests
`pg_allowances.rs`: 1. The cases of `packages/db/src/billing/sandbox-allowance*.test.ts`, each with its numbers. 2. A4 table: 29, 30, 31 January; leap year; yearly start 31 August. 3. A run that began before the period, one still open, one of another organization (A10). 4. A grant of the operator counts in its period only (A5). 5. A7 for every reason that gives `null`.
`pg_billing_status.rs`: 6. `billing/status` before signing up, in trial, cancelled trial, own-key month and year, monthly credits, free tier, free period ended, `past_due`: complete JSON compared with TS (`byok-plan.postgres.test.ts:66-239`, `byok-trial.postgres.test.ts`, `billing.postgres.test.ts:75-92`). 7. Member and guest: no owner fields; guest sees their own organization. 8. Eight status calls at once with one pending grant → applied once. 9. Former member → `FORBIDDEN`; signed out → 401; off → `Billing is not enabled`. 10. The price is read once per hour and an error gives `null` (S13). 11. Refresh after a paid checkout shows access (S14). 12. An unapplied referral code error fails the call (S1).
`pg_computer_sizes.rs`: 13. `byok-plan.postgres.test.ts:463`, and the `C` rules: a page of runs, the total, the hour price of each kind, another organization sees nothing. 14. Two `set` at once for account and space → computers end at `standard`, both choices stored. 15. Another organization's space → nothing changes. 16. Restart: the size is read back.
Invariants with concurrency and repeats (numbers = the tests above): a status read by many at once gives a pending grant once (8); a used stretch counts in one period only (3).

## Traps
- Absent fields are left out, not `null`; `canManage` fields only as `true`. `monthlyAmountCents`, `price`, `byokFreeUntil`, `computerHoursLeft` are `null` when empty.
- `SUM(...)::float8`; hour sums are floating point, rounding happens once, at A11.
- A row without `billing_accounts` or `model_credit_accounts` is a normal state.
- The TypeScript server may have stored `computers.size` values that are no longer offered.

## Open points
- T2 answered `cloudComputers/size` from memory. This package replaces it; the coordinator tells that lane.
- S4's "managed model" comes from the models area (`resolve_deployment_model`). Until it exists pass `false`; then `purchaseCredits` is refused (BIL-11 P1).
