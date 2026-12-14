# BIL-1 · Verifying the billing journal and sequences in the real base schema

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing (the real TS base schema `0001_base.sql` from `OPS-1` / foundation already contains the triggers, checks, partial indexes, and `leases_fence_seq`) |
| Grade | **C** money. Deep review of the verification suite |
| Size | 0 procedures · 0 SQL migrations · about 350 lines of PostgreSQL verification tests |
| Files you may create or edit | new `crates/db/tests/pg_billing_journal.rs` |
| Shared lines | none |

## Scope
TS writes the money journal `billing_audit_events` from PostgreSQL triggers, not from application code. With the real base schema (`0001_base.sql`, exported from the migrated TS database in the foundation step), all journal triggers, append-only protections, immutable attribution rules, non-negative credit-lot checks, ledger partial indexes, and `leases_fence_seq` already exist on every test database and fresh Rust installation.

This package adds the PostgreSQL verification suite `crates/db/tests/pg_billing_journal.rs` proving every one of those database invariants works as expected before BIL-2 and BIL-3 build on them.

Not here: any SQL migration file (none is added — `00-common.md` forbids migrations and the base schema already has these rules); any Rust code that reads or writes the ledger (BIL-2, BIL-3).

## Today in Rust
- `crates/db/migrations/0001_base.sql` (exported from the migrated TS database, OPS-1) already defines `billing_audit_events`, the journal triggers (`billing_audit_no_mutation`, `credit_audit_revision`, `usage_audit_revision`, `lot_audit_revision`, `credit_audit_write`, etc.), `Credit attribution is immutable`, credit-lot non-negative checks, partial indexes, and `leases_fence_seq`.
- Nothing in Rust tests those triggers and invariants end-to-end yet.

## Tables
`billing_audit_events` (`id`, `source` unique, `kind`, `organizationId`, `callId`, `userId`, `spaceId`, `provider`, `model`, `providerRequestId`, `amountMicros`, `currency`, `details` JSONB, `createdAt`), `model_credit_entries`, `model_credit_lots`, `model_credit_accounts`, `usage_records`, `spaces`, `leases`, `leases_fence_seq`.

## Behaviour
TS root for the references: `/home/michel/projects/rakazo/packages/db/prisma/migrations/`.

| Id | Rule | TS file:line |
|---|---|---|
| J1 | `billing_audit_events.id` defaults to `gen_random_uuid()::text`. | `20261023000300_billing_audit/migration.sql:14` |
| J2 | `UPDATE`, `DELETE` and `TRUNCATE` on `billing_audit_events` fail with `Billing audit events are append-only` (statement trigger `billing_audit_no_mutation`). | same file `:28-30` |
| J3 | Every `UPDATE` of `model_credit_entries`, `usage_records` and `model_credit_lots` sets `auditRevision` to the old value + 1, whatever the statement wrote there (row triggers `credit_audit_revision`, `usage_audit_revision`, `lot_audit_revision`). | same file `:31-34`; `20261023000500_credit_expiration/migration.sql:18` |
| J4 | `INSERT` or `UPDATE` of a ledger entry writes one journal row with source `credit:<entry id>:<auditRevision>`, the entry's attribution columns, `amountMicros` = new amount minus old amount (old is 0 on insert), and `details = {"entry": <new row>, "previous": <old row or null>}` (trigger `credit_audit_write`). | `20270110000000_model_credit_grant/migration.sql:6-24` |
| J5 | `kind` of that row, first match wins: insert and pending → `reservation`; insert and source starts with `grant:` → `grant`; insert → `purchase`; old pending and new not pending → `settlement`; source starts with `purchase:` and delta below 0 → `refund`; delta not 0 → `correction`; `usage` changed → `receipt`; `providerRequestId` changed → `provider_request`; otherwise `reconciliation`. | same file `:11-20` |
| J6 | `INSERT` or `UPDATE` of a usage record writes one journal row with source `usage:<id>:<auditRevision>`, kind `usage` on insert and `usage_correction` on update, the record's attribution, `details` = the whole new row, amount 0. Its organization is that of the ledger entry with the same `callId`, else the organization of the space. | `20261023000300_billing_audit/migration.sql:54-63` |
| J7 | `DELETE` of a credit account writes a journal row `closed:<uuid>`, kind `account_closed`, `details` = the old account. | same file `:64-70` |
| J8 | `INSERT` or `UPDATE` of a lot writes source `lot:<id>:<auditRevision>`, kind `credits_expired` when `expiredMicros` rose, else `credit_allocation`, `details` = the new lot, amount 0. | `20261023000500_credit_expiration/migration.sql:19-26` |
| J9 | An `UPDATE` of a ledger entry that changes `organizationId`, `callId`, `userId`, `spaceId`, `provider`, `model` or `source`, or changes `providerRequestId` when it was already set, fails with `Credit attribution is immutable`. Setting `providerRequestId` from NULL is allowed. | `20261023000400_billing_audit_access/migration.sql:6-15` |
| J10 | Lots: `availableMicros >= 0`, `usedMicros >= 0`, `expiredMicros >= 0`. | `20261023000500_credit_expiration/migration.sql:7-9` |
| J11 | Partial indexes, same names as TS: `model_credit_lots_due_idx`, `model_credit_entries_unallocated_idx`, `model_credit_entries_released_idx`, `model_credit_entries_purchases_idx`, `model_credit_lots_available_idx`, `billing_audit_events_user_credit_amount_idx`. | `20261023000600…:2-16`, `20261023000700…:2-7`, `20261211120001…:2-4` |
| J12 | Sequence `leases_fence_seq` BIGINT, set to one above the largest `fence` in `leases`. | `20261224130000_lease_fence_sequence/migration.sql:4-6` |

## Access
None. The journal is internal; no procedure returns its rows.

## Transactions and order
The triggers run inside the statement's own transaction: a rolled-back ledger change leaves no journal row.

## Build steps
1. Write `crates/db/tests/pg_billing_journal.rs` using the shared real-schema test database helper (`00-common.md`), inserting required parent rows (`organization`, `"user"`, `spaces`, `model_credit_accounts`) first so foreign keys pass.
2. Run `cargo test --locked -p rakazo-db` and `cargo clippy --locked --all-targets -p rakazo-db -- -D warnings`.

## Acceptance tests
`crates/db/tests/pg_billing_journal.rs`:
1. Triggers, partial indexes (J11), and `leases_fence_seq` exist after `0001_base.sql`.
2. Insert a pending entry of −2,000,000 → one row `credit:<id>:0`, kind `reservation`, amount −2,000,000 (J4, J5).
3. Update it to not pending and −250,000 → row `credit:<id>:1`, kind `settlement`, amount +1,750,000; `details.previous.amountMicros` is −2,000,000 (J3, J4).
4. One case for each remaining kind of J5: grant, purchase, refund, correction, receipt, provider_request, reconciliation.
5. The sum of the journal for an organization equals the sum of its entries after twenty mixed inserts and updates from four connections at once (J4).
6. Usage insert and update with a matching entry, and without one but with a space (J6).
7. Update, delete and truncate of the journal fail with the J2 message.
8. Each attribution column of J9 changed alone fails; `providerRequestId` NULL → value passes, value → other value fails.
9. A lot with a negative column fails; a lot whose `expiredMicros` rises writes `credits_expired` (J8, J10).
10. Account deletion writes `account_closed` (J7).
11. A statement inside a transaction that rolls back leaves no journal row.
12. `nextval('leases_fence_seq')` from eight connections gives eight different, rising numbers (J12).
Invariants with concurrency and repeats (numbers = the tests above): the sum of the journal equals the sum of the entries after parallel writes (5); the journal is never changed or removed (7); fences never repeat (12).

## Traps
- Remember foreign keys and `updatedAt` without defaults on insert (`00-common.md` "The database schema").
- Timestamps inside `details` are text made by PostgreSQL from `TIMESTAMP(3)` (without zone). Nothing may parse them with zone assumptions.
- Application code must never insert rows with the prefixes `credit:`, `usage:`, `lot:` or `closed:`. Other prefixes (`usage-cap:`, `balance:`, `computer-allowance:`) are written by later packages.

## Open points
- None (the real base schema provides all rules; no migration is added).
