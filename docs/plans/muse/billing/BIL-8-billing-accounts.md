# BIL-8 · Who pays: billing accounts, access, trials, seats and the checkout lease

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-1, BIL-2, MTG-1 (`crates/db/src/leases.rs`; `0001_base.sql` already includes `leases_fence_seq`) |
| Grade | **C** money and roles |
| Size | 0 procedures · about 900 new lines |
| Files you may create or edit | new `crates/db/src/billing/accounts.rs`, `crates/db/src/billing/access.rs`, `crates/db/src/billing/trials.rs`, `crates/db/src/billing/owners.rs`, `crates/db/src/billing/checkout_lease.rs`; `crates/db/src/billing/mod.rs` (module lines); new `crates/db/tests/pg_billing_accounts.rs` |
| Shared lines | none |

## Scope
The database layer between a person and a paying organization: which organization pays for a person in a space, who its owners are, whether it may run bots, its stored subscription snapshot, the one free trial per person, the seat number, and the lease that lets one checkout, cancellation or plan change happen at a time.

Not here: provider calls (BIL-9, BIL-11), the credit wallet (BIL-2), procedures.

## Today in Rust
- `bins/api/src/rpc_billing2.rs:594` `has_billing_access` and `:598` `needs_portal`: same rules, in memory mode. Write them again as public pure functions in `access.rs`; leave the old ones.
- `rakazo_contracts::billing`: `ByokTier`, `byok_tier_terms`.
- `crates/db/src/leases.rs` (MTG-1): `with_lease`, `assert_lease_held`, `LeaseError`. Use it; write no second lease module.

## Tables
- `billing_accounts`: `organizationId` PK, `customerId` unique, `creditAmountCents`, `byokPriceCents`, `seats` INTEGER, `byokInterval`, `byokTier`, `subscriptionId`, `subscriptionItemId`, `priceId`, `status`, `cancellationReason`, `cancellationComment` TEXT, `trialEndsAt`, `currentPeriodStartsAt`, `currentPeriodEndsAt`, `endedAt`, `subscribedAt`, `paidAt`, `syncedAt`, `cancelAtPeriodEnd` BOOL, `createdAt`, `updatedAt` (no default).
- `free_byok_tiers`: PK (`organizationId`, `tier`), `expiresAt`.
- `user`: `billingTrialUsedAt`, `byokTrialUsedAt`, `byokTrialCheckoutOrganizationId`, `byokTrialCheckoutExpiresAt`.
- `member`: `organizationId`, `userId`, `role` (comma list), `createdAt`. `space_members`: `spaceId`, `userId`. `spaces`: `id`, `organizationId`, `isDefault`, `deletingAt`. `leases`: `key`, `fence`, `expiresAt`.

## Behaviour
TS: `B` = `packages/db/src/billing/billing.ts`, `K` = `apps/api/src/billing/checkout-lease.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| O1 | Owner: the role is a comma list; one part, trimmed, is exactly `owner`. SQL may preselect with `contains 'owner'`, the exact check follows. Guest: the whole role is exactly `guest`. | `B:429`, `B:573-579` |
| O2 | `owned_organization_id(user)`: of the organizations the user owns, the membership created first whose default space is not being deleted. None → isolation error (`NOT_FOUND` as in the example area). | `B:423-447` |
| O3 | `organization_for_member(space, user)` → `{organization_id, is_owner}`: the space's organization; a guest pays with O2 and counts as owner there; not a member of the organization → nothing. | `B:449-473` |
| O4 | `organization_owner_id(org)`: the first owner by membership date. `owned_billing_accounts(user)`: accounts of all organizations the user owns. | `B:475-488`, `B:560-571` |
| O5 | `seat_count(org)`: members whose role is not `guest`, at least 1. | `B:412-421` |
| A1 | `has_billing_access(status)`: `trialing` or `active`. `needs_billing_portal(status)`: `past_due`, `unpaid`, `paused`. | `B:9-13`, `B:353-356` |
| A2 | `has_model_access(mode, balance, byok_free_until, status, now)`: A1 → yes. Mode `byok` → yes when the standard tier has no price, or when no portal is needed and the free period is still running; nothing else, also not a balance. Other modes → yes when the balance is above 0, or when the standard tier has no price and the mode is `credits`. | `B:15-37` |
| A3 | `active_free_tier(mode, tiers, status, now)`: only mode `byok` without access and without portal state: the highest tier (order of the contract, last first) with a term after now, with its end. | `B:49-68` |
| A4 | `member_has_model_access(space, user)`: not a member of the space → no. Guest → the access of O2's organization. Else the space's organization. Missing account = no mode, balance 0. `space_has_model_access(space)`: the space's organization. | `B:226-268` |
| C1 | `create_billing_account(org, customer)`: the first stored customer stays; return the stored row. | `B:277-297` |
| C2 | `replace_billing_customer(org, old, new)`: only when the stored customer is `old`: set the new one and clear every subscription column and `syncedAt`; keep `subscribedAt` and `paidAt`. Return the stored row, whichever customer it has. | `B:299-334` |
| Y1 | Sync ordering: `begin_snapshot()` reads `clock_timestamp()` from the database before the provider is asked. | `B:368-372` |
| Y2 | `write_snapshot(customer, started_at, snapshot or none)`: write all columns (none = all NULL, not cancelling) and `syncedAt = started_at` only where `syncedAt` is NULL or lower. | `B:373-394` |
| Y3 | With a snapshot, also when Y2 wrote nothing: set `subscribedAt` when NULL, mark the owners' trial as used (T5). With `paidAt`: set it when NULL. | `B:395-407` |
| Y4 | Result: true when Y2 wrote or an account for the customer exists. | `B:408-410` |
| T1 | `owner_had_trial(user, plan, for_org)`: `billingTrialUsedAt` set → yes. Plan `byok`: `byokTrialUsedAt` set → yes; a checkout hold that has not expired for another organization → yes. Then: the user owns an organization with `subscribedAt`, or for `byok` one with any `byokFreeUntil`. | `B:497-538` |
| T2 | `organization_owner_had_trial(org, plan)`: any of its owners. | `B:540-558` |
| T3 | `reserve_byok_trial(org)`: all owners at once in one update: both "used" marks NULL and the hold is NULL, this organization's, or expired. Hold for 24 hours. Every owner must be updated, else the result is "not reserved". No owner → not reserved. | `B:152-180` |
| T4 | `release(org, hold)` and `extend(org, hold)` act only where the stored expiry equals the hold's; extend sets now + 24 h. `release_all(org)` clears every hold of the organization. | `B:182-224` |
| T5 | `mark_owners_trial_used`, `mark_owners_byok_trial_used`: set once, for members whose role contains `owner`. | `B:112-138` |
| T6 | `extend_byok_free_period(org, days, tier?)`: with a tier: insert or extend `free_byok_tiers` from the later of its end and now, and raise `byokFreeUntil` to that end when later; without: `byokFreeUntil` = later of its value and now, plus days. Then T5 for the own-key trial. One statement, so concurrent grants add up. | `B:74-103` |
| T7 | `keep_organization_trial_use(org)`: before billing rows are deleted, mark the owners when the organization subscribed or had free days. | `B:490-495` |
| L1 | `with_checkout_lease(org, work, discard)`: `with_lease` with key `billing-checkout:<org>`, term 120 s. While another holds it, try again every 250 ms for at most 120 s. | `K:12-13`, `K:36-72` |
| L2 | `under_lease(write)`: a transaction with `SET LOCAL lock_timeout = '2s'`, then `assert_lease_held`, then the writes. A lock timeout (`55P03`) or a lost lease → busy. | `K:37-55`, `B:336-351` |
| L3 | After the work, assert the lease once more; when it is lost, run `discard(result)`, then the error. | `K:57-63` |
| L4 | Busy error: `CONFLICT`, code `CONFLICT`, `Billing is busy; try again shortly`. | `K:15-20`, `K:73-77` |

## Access
Repository only. O1–O3 are the base of every access rule in BIL-9 to BIL-12; they are read fresh each time, never from the session.

## Transactions and order
C1, C2, Y2, Y3, T3–T6 are single statements or short transactions. Lock order when several are needed: lease row (shared) → credit account → billing account → user. Work under the lease calls the provider between transactions, never inside one.

## Build steps
1. `owners.rs`. 2. `access.rs` (pure + A4). 3. `accounts.rs`. 4. `trials.rs`. 5. `checkout_lease.rs`.

## Acceptance tests
`crates/db/tests/pg_billing_accounts.rs`:
1. Roles `owner`, `admin,owner`, ` owner `, `co-owner`, `member`, `guest` against O1.
2. A guest in somebody's space: O3 gives their own organization; after they leave the space's organization: nothing.
3. A table for A2 and A3 with every status × mode × balance × free period (cases of `billing.test.ts`).
4. Two `create_billing_account` at once with two customers → one row, both callers see the same customer (C1).
5. Out-of-order syncs: A begins, B begins and writes, A writes → B's data stays (Y1, Y2); `subscribedAt` is set once.
6. `write_snapshot` for a deleted subscription clears the columns and keeps `subscribedAt`, `paidAt`.
7. One owner, two organizations, `reserve_byok_trial` at once → one hold (T3). Two owners, one of whom used the trial → not reserved and the other is free again (see Traps).
8. A newer hold is not released by the older attempt (T4). An expired hold of another organization can be taken.
9. Two `extend_byok_free_period(30)` at once → 60 days (T6).
10. Seats: 0 members → 1; guests do not count.
11. Two checkouts of one organization at once run one after the other, two organizations side by side; after a lapse another holder takes over and a write of the first → busy (L1, L2).
12. `discard` runs when the lease was taken over during the work (L3). 13. Busy after the deadline with the exact error (L1, L4; the waiting time is a parameter so the test can shorten it).
Invariants with concurrency and repeats (numbers = the tests above): one billing row for an organization (4); one trial for an owner (7); one lease holder, and a holder that lost the lease writes nothing (11, 12); an older snapshot never replaces a newer one (5).

## Traps
- T3 updates the owners that qualify even when one does not. The caller must treat "not reserved" as no trial; TS leaves the partial holds, they expire or are cleared by `release_all`. Keep that and assert it.
- T4 compares timestamps: round the expiry to milliseconds before writing, or the Rust base (microseconds) never matches.
- `updatedAt` of `billing_accounts` and `user` is set by hand.

## Open points
- None.
