# BIL-12 · Gifts: administrator grants and credit codes

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-2, BIL-8, BIL-9 (`BillingPg`); T2 (administrator check) |
| Grade | **C** gives money away. Tests 1–9 exist before the run |
| Size | 5 procedures · about 550 new lines |
| Files you may create or edit | new `crates/db/src/billing/access_grants.rs`; `crates/db/src/billing/mod.rs` (module line); new `bins/api/src/billing_pg/grants.rs`, `bins/api/src/billing_pg/credit_codes.rs`; `bins/api/src/billing_pg/mod.rs` (module lines, routes); new `bins/api/tests/pg_access_grants.rs` |
| Shared lines | `pg_procedures.rs`: `accessGrants/list`, `accessGrants/codes`, `accessGrants/create`, `accessGrants/revoke`, `billing/redeemCreditCode` |

## Scope
`accessGrants/list`, `codes`, `create`, `revoke`, `billing/redeemCreditCode`, and `apply_access_grants`, which BIL-10 calls when an owner reads billing.

Not here: grants from the command line (BIL-20, same repository functions); the page `/redeem/<code>` (web).

## Today in Rust
`rpc_billing2.rs`: `parse_credit_codes` (:407), `parse_dollars_cents` (:446), `valid_email` (:479), `grant_dto` (:2912) are tied to memory mode. Make the first two `pub(crate)` and call them when their results equal the rule K1 for the cases of test 1; else write K1 new in `credit_codes.rs`. The administrator check of T2 is the function `computers/status` uses; call it.

## Tables
`access_grants`: `id`, `email`, `creditCents` INTEGER, `freeMonths` INTEGER, `byokTier`, `createdById`, `organizationId`, `appliedAt`, `revokedAt`, `code`, `createdAt`; unique (`code`, `email`). `user.email`, `user.emailVerified`.

## Behaviour
TS: `G` = `apps/api/src/auth/access-grants.ts`, `C` = `apps/api/src/billing/credit-codes.ts`, `A` = `apps/api/src/routes/account.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| K1 | `CREDIT_CODES`: entries separated by commas, `CODE:dollars` or `CODE:dollars:max`. Code upper case, `^[A-Z0-9_-]{8,64}$`; dollars `^\d{1,4}(\.\d{1,2})?$`, above 0 and at most 100,000 cents; max `^[1-9]\d{0,5}$`; no repeated code. Otherwise the start stops: `CREDIT_CODES must list CODE:dollars or CODE:dollars:max-accounts, with codes of 8 to 64 letters, digits, _ or -`. | `C:9-37` |
| A1 | The four administrator procedures: not an administrator → the error of the administrator check; then model credits off → `NOT_FOUND` `Model credits are not enabled`. | `A:981-985` |
| G1 | `list`: rows without `code`, newest first, at most 200. Status `revoked`, else `applied`, else `pending`; `createdBy` = the creator's e-mail or `null`; `byokTier` only when it is a known tier. | `G:17-43` |
| G2 | `codes`: in the order of the setting; `claims` = number of rows with this code, applied or not; `url` = web origin + `/redeem/` + encoded code. No codes → `[]`. | `G:45-65` |
| G3 | `create`: e-mail trimmed, lower case, at most 254, valid; `creditCents` 0–100,000; `freeMonths` 0–12; both default 0 and not both 0 (`Grant credits, free months, or both`). | `G:67-80`, `packages/contracts/src/billing/access-grants.ts:5-14` |
| G4 | `revoke`: sets `revokedAt` where `organizationId` and `revokedAt` are NULL. Missing → `NOT_FOUND` `Grant not found`. Already claimed and not revoked → `CONFLICT` `Already applied`. Already revoked → the row again. | `G:82-92` |
| P1 | `apply_access_grants(user, email, org)`: open rows of this e-mail (lower case) with `organizationId` NULL or this organization, not applied, not revoked. None, or the user's e-mail is not verified → nothing. | `G:94-113` |
| P2 | For each: claim it by setting `organizationId` under the same conditions; no row changed → next. Credits above 0 → BIL-2 P1 with id `grant_<id>`. | `G:114-124` |
| P3 | Then one transaction: `appliedAt` where NULL; nothing changed → stop. Create the credit account when missing; free months × 30 days with the grant's tier (BIL-8 T6); mode NULL becomes `credits` when credits were given, else `byok`. | `G:125-147` |
| R1 | `redeemCreditCode {code}` trimmed, 1–64. Upper case; unknown, or model credits off → `NOT_FOUND` `That code isn't valid`, code `CREDIT_CODE_INVALID`. Answer `{creditCents}`. | `A:247-256` |
| R2 | Only an owner; default space being deleted → `CONFLICT` `Organization is being deleted` (BIL-11 M1). E-mail not verified → `FORBIDDEN` `Verify your email to redeem a code`, code `CREDIT_CODE_EMAIL_UNVERIFIED`. | `apps/api/src/billing/billing.ts:972-980`, `G:160-169` |
| R3 | A row of (code, e-mail) with `appliedAt` → `CONFLICT` `You already redeemed this code`, `CREDIT_CODE_REDEEMED`. A row without it is finished now, for the organization stored in it. | `G:170-178`, `G:191-194` |
| R4 | New: count of rows ≥ max → `CONFLICT` `This code has been fully redeemed`, `CREDIT_CODE_USED_UP`. Insert with e-mail, code, cents, organization; a unique violation → R3's error. In Rust count and insert run in one transaction under `advisory_lock(tx, "credit-code", code, Pair)` (MTG-1), so the limit is exact. | `G:179-190` |
| R5 | Then P1–P3, then the organization change signal (ORG-1 S2) for the credited organization. | `G:193`, `apps/api/src/billing/billing.ts:979` |

## Access
A1 and R2. A former administrator is refused at the next call. The caller never chooses an organization.

## Transactions and order
Claim → credits → applied, as in P2 and P3. A stop between any two steps is finished by the next call, because the claim stays and the purchase id is fixed.

## Build steps
1. `credit_codes.rs` K1, read once at start. 2. `access_grants.rs` G1–G4. 3. P1–P3. 4. Redemption. 5. Mount.

## Acceptance tests
`bins/api/tests/pg_access_grants.rs`:
1. K1: each rejected form gives the one text; `aBcd1234:5.5:3` is accepted as 550 cents, 3 accounts.
2. The eight cases of `apps/api/src/auth/access-grants.postgres.test.ts:59-178`.
3. One account redeems one code eight times at once → one success, seven `CREDIT_CODE_REDEEMED`, credits once (R3, R4).
4. Ten accounts, limit 3, at once → exactly 3 succeed (R4).
5. The same person owning two organizations, both at once → one gets the credits.
6. `apply_access_grants` from five callers at once, with credits and 2 free months → credits once, 60 days once (P2, P3).
7. Revoke and apply at once → either revoked and nothing given, or applied and `Already applied`; never both (G4, P2).
8. Stop after the claim, after the credits, before `appliedAt`; run again → given once.
9. Unverified e-mail → nothing given; after verification the next call gives it.
10. Member who is no owner → `FORBIDDEN`; administrator list as a member → refused; signed out → 401; billing off → `Billing is not enabled`; credits off → A1 text.
11. 201 grants → 200 (G1). Restart: a pending grant is applied by the new process.
Invariants with concurrency and repeats (numbers = the tests above): one redemption for a person and never more than the code's limit (3–5); a grant gives its credits and months once, also after a stop in the middle (6, 8); revoked and applied exclude each other (7).

## Traps
- The `lower(email)` comparison is on the stored lower-case value; lower the account's address in Rust the same way.
- G4: "claimed" is `organizationId`, not `appliedAt`.
- `creditCents` is INTEGER; convert before multiplying by 10,000.

## Open points
- None.
