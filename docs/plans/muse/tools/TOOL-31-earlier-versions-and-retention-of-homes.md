# TOOL-31 · Earlier versions of a computer's files, retention, left-over machines

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-41 (versions, sweep of the store), TOOL-42 (only for remote disks), TOOL-20, TOOL-13, TOOL-14, MTG-1, BIL-8 and BIL-9 (accounts, `sync`), ACC-21 (mail layout) |
| Grade | C: deletes people's files for good. Cases marked † exist before the run; deep review. |
| Size | 2 procedures, 1 job, 2 sweeps, 1 mail · about 900 new lines without tests |
| Files you may create or edit | new: `crates/db/src/home_retention.rs`, `crates/computers/src/{retention,machine_cleanup}.rs`, `bins/worker/src/sweeps/home_storage.rs`, `bins/worker/src/machine_cleanup.rs`, `bins/api/src/rpc_home_versions_pg.rs`, `bins/worker/tests/pg_home_retention.rs`, `bins/api/tests/pg_home_versions.rs` |
| Shared lines | areas blocks of `jobs.rs`, `sweeps/mod.rs`; allow list: `computer/homeVersions`, `computer/restoreHomeVersion`; module lines |

## Scope

`computer.homeVersions`, `computer.restoreHomeVersion`; job `computer.machine-cleanup`; the sweep that calls TOOL-41 T41-15 (and TOOL-42's); the hourly sweep that warns about and deletes homes of accounts that ended, with its mail.

## Today in Rust

T2 answers `homeVersions` from `computer_home_versions` without the store and `restoreHomeVersion` without moving the stored revision. The rest is missing.

## Tables

`computers`, `computer_home_versions`, `home_deletion_notices` (`computerId`, `warnedAt`, `deleteAfter`), `spaces`, `organization`, `member`, `user`, `billing_accounts`, `model_credit_accounts`, `model_credit_lots`, `computer_runs`, `runs`, `bots`, `leases`.

## Behaviour

`C` = `apps/api/src/routes/computer.ts`, `V` = `packages/adapters/src/storage/home-versions.ts`, `M` = `packages/adapters/src/computers/machine-cleanup.ts`, `SC` = `packages/adapters/src/computers/sandbox/sandbox-cleanup.ts`, `H` = `apps/api/src/computers/home-retention.ts`.

### Versions

| Id | Rule | TS |
|---|---|---|
| T31-1 | Versions exist only with the object store, for a computer without a remote disk, of a kind whose stored home is not just a backup. Else: list empty; restore 400 `Earlier versions are not kept for this computer`. | C:93-102, 400-421 |
| T31-2 | List: T41-16 as `{id, savedAt}`. No computer: empty. | C:400-410 |
| T31-3 | Restore: another person holds the screen → busy as everywhere. Then one transaction in the order and with the texts of V:184-257: other storage or version gone → 404 `That version is no longer kept`; `quarantined` → the cited conflict; running or maintenance → `Stop the computer before restoring an earlier version`; same revision → done; keep the current one as a version; move `homeStorageRevision` and `homeRevision` conditionally; `restorePending` when a machine is there. Not moved: read again, say what it was, else `The computer's files changed meanwhile. Try again.` | C:411-421; V:30-53, 184-257 |

### Machines that no computer owns

| Id | Rule | TS |
|---|---|---|
| T31-10 | A provider that makes a machine writes a job first (TOOL-44 on), due after 15 min + 60 s; deletes it when the row has the machine. `delete_unreferenced`: 4 tries of 10 s within 20 s, then the job now. Writing the job: 3 tries. | SC:5-98 |
| T31-11 | The job: a computer has this machine → keep. A computer with this `homeKey` is `booting` → error, the queue tries again. Else the provider deletes it by id, 30 s. The last try writes `sandbox.cleanup_exhausted`. | M:13-76 |

### Retention

| Id | Rule | TS |
|---|---|---|
| T31-20 | Runs hourly, only with a mail service, with billing, and with an object or remote-disk store. A server without billing keeps every home. | `apps/api/src/app.ts:645-662` |
| T31-21 | Candidate: a stored home or a remote disk, and a kind whose stored home is not only a backup. Notices of others are deleted. | H:71-75, 107-109 |
| T31-22 | **Due**: never while the plan is live (`needsBillingPortal` or `hasModelAccess`). Start = the later of the last use and the newest credit lot. Paid before: 30 days after the later of the end of the plan and the start, reason `plan-ended`. Else 90 days after the start, `unused`. | H:18-21, 54-69 |
| T31-23 | Last use: the latest of creation, last save, newest run of any of its bots, newest record of running time. Read only for computers that are `stopped`, `suspended` or `error` and have no live plan. | H:194-232 |
| T31-24 | Page of 500 by id. Warned, date passed, and the due date not later than promised → delete. Warned but moved later, or not due within 7 days → notice deleted. Due within 7 days → group by organization and reason. | H:119-141 |
| T31-25 | **Warning**, group after group: for `unused` read the payment again; make notices; lease `home-deletion-notice:<organization>` 2 min; read due dates again; delete notices that are not due any more; mail to the oldest owner in their language; then `warnedAt`, `deleteAfter`. Day in the mail: start of the UTC day in 7 days; `deleteAfter` = two days later. No owner: log, nothing else. | H:238-321 |
| T31-26 | **Delete**: for `unused` read the payment again (once for each organization). Remote disk: first revoke the mount token and drop the local copy, only when due and idle. Then one transaction: lock computer and notice, then the organization, the billing rows for share; compute the due date **again** with all conditions; empty the storage columns, delete versions and notice. | H:111-118, 328-449 |
| T31-27 | The objects go with TOOL-41's sweep, because no row names them. | TOOL-41 T41-15 |

## Access

Versions: T2's lookup. Sweeps and job: the system.

## Transactions and order

Computer → notice → organization → billing. The mail is sent under the lease, outside a transaction; the mark is written after it, with the lease checked.

## Build steps

1. `home_deletion_due` as a pure function, with the TypeScript cases. 2. Last use in SQL. 3. Warning. 4. Deleting. 5. Versions. 6. Machine job.

## Acceptance tests

Port `apps/api/src/computers/home-retention.test.ts`, `home-retention.postgres.test.ts`, `packages/adapters/src/computers/machine-cleanup.postgres.test.ts`. † Plan bought between warning and deletion; computer started in the same second; credit bought; payment known only to the payment service; warned home whose due date moved; mail fails (no date written); two workers; organization without an owner; home of another organization untouched; machine of a computer that is just starting.

## Traps

- If a value cannot be read, nothing is deleted.
- While TypeScript still runs on the same database its API does this sweep too; the lease and the conditions in the last transaction keep both correct.

## Open points

None.
