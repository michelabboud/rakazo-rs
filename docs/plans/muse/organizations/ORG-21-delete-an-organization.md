# ORG-21 · Delete an organization; finish deletions that stopped

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-7, ORG-2, BIL-8 (`keep_organization_trial_use`), the billing package that cancels subscriptions (BIL-11), the connections package that owns `connection.cleanup` and `connection.hosted-sign-in-cleanup` |
| Grade | **C** (irreversible, touches billing and connected accounts). Before the run Ari or Opus writes `bins/api/tests/pg_organization_deletion_acceptance.rs`. Deep review after the run |
| Size | 1 procedure, 1 hourly sweep; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/organization_deletion.rs`, `bins/api/src/organization_deletion.rs`; edit `bins/api/src/rpc_orgs_pg/deletion.rs`, `bins/api/src/rpc_orgs_pg.rs` (one match arm), `crates/db/src/row_cascade.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod organization_deletion;` · `bins/api/src/lib.rs`: `mod organization_deletion;` · `bins/api/src/main.rs`: start the sweep in PostgreSQL mode · `bins/api/src/pg_procedures.rs`: `organizations/remove` |

**OG** = `packages/db/src/spaces/organizations.ts`, **A** = `apps/api/src/account/account-deletion.ts`, **OC** = `apps/api/src/integrations/organization-connection-deletion.ts`.

## Scope

`/rpc/organizations/remove` and the hourly sweep that finishes deletions which stopped part way.

Not in it: account deletion (account area; it calls `claim`, `delete_organization` and ORG-7), cancelling at the payment provider itself (billing), removing an authorization at a connector (connections).

## Today in Rust

In memory only (`bins/api/src/rpc_orgs.rs`, `organizations/remove`). Reuse: `space_deletion::{claim_in, delete_claimed_in}`, `bot_teardown::destroy_bot`, leases, `system_tx`.

## Tables

`organization`, `member`, `invitation`, `spaces`, `billing_accounts`, `connections` (`organizationId`, `provider`, `providerRef`, `status`, `connectorId`), and the tables that O9 names.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| O1 | The caller is an owner of the organization (the comma rule of ORG-2), else 404 "Resource not found". Checked before the lease. | OG:174-188; A:248-249 |
| O2 | Lease `organization-deletion:<id>` of 5 minutes; held: 409 "Space deletion is already in progress". The whole attempt has a time limit of 15 minutes. | A:45, 254, 358-366 |
| O3 | Claim, one `SERIALIZABLE` transaction: lock name `organizations:<user>` → owner again → another member who is not `guest`: 400 `BAD_REQUEST` "An organization with other members cannot be deleted" → no other live organization owned by the caller: 400 "Your only organization cannot be deleted" → lock name `organization-spaces:<org>` → a claimed space of it with `deletingAt` in the last 5 minutes: O2's answer → take over older claims → claim every space, in the order `createdAt`, `id`, with the one claim id `organization-deletion:<org>:<uuid>`. `fresh` = there was no older claim. | OG:31-45, 193-260; `packages/db/src/spaces/spaces.ts:837-875` |
| O4 | From then on the organization is hidden: "live" in ORG-2 means that its default space is not being deleted. | A:235; ORG-2 |
| O5 | Then, checking the lease before each step: calendars of every space disconnected (ORG-7 D7, all tried, first error returned) → `keep_organization_trial_use` → subscriptions cancelled → connections (O6) → stored artifact files → every bot and computer (strict) → every space with `delete_claimed_in` → the organization row goes with its last space; an organization without a space is deleted alone. | A:282-350, 402-481 |
| O6 | Connections with a provider reference, per provider (compared in lower case), under that provider's lock and with the lease checked: a hosted sign-in that never finished gets a job `connection.hosted-sign-in-cleanup` at its expiry (now if it has none); every other one a job `connection.cleanup` as a backup. All of them become `revoked`. After that commit the cleanup is tried at once; a failure brings the job forward and is logged. The jobs must work when the organization no longer exists. | OC:17-91 |
| O7 | Failure before the subscriptions were cancelled, with a fresh claim: the claim is given back, the organization is listed again. After that, or with a claim taken over: `deletingAt` of all its spaces is set to the epoch, so that the next attempt can start at once. Cut off by the time limit or a lost lease: nothing is changed; the claim ages. | A:273-280, 365-371; OG:262-289 |
| O8 | Use MTG-1's `with_lease(pool, key, LeaseOptions::new(ttl).on_renew(…), work)` so each renewal sets `deletingAt` of the claimed spaces to now; no row and spaces still there: the hook returns `Ok(false)` (attempt lost). | A:258-272 |
| O9 | The database removes with the organization: `member`, `invitation`, `organization_model_connections`, `billing_accounts`, `referral_codes`, `referrals` (both organization columns), `computer_allowance_grants`, `media_charges`, `agent_skills`, `connections`, `capability_installs`, `secrets`, `mcp_servers`, `organization_logins` (with grants), `model_credit_accounts`. Audit and security events stay. | `packages/db/prisma/schema.prisma` (relations to `Organization`) |
| O10 | Audit `organization.deleted` with the organization id, target `organization`/id/name as read at the start. | A:250-253, 351-356 |
| O11 | Answer `{ok:true, activeSpaceId}`: the default space, not being deleted, of the caller's oldest own organization (`createdAt`, then id). None: 404. | `apps/api/src/routes/organizations.ts:291-300`; OG:328-341 |
| W1 | The sweep, once an hour: every organization with a space whose `deletionClaimId` starts with `organization-deletion:` and whose `deletingAt` is older than 5 minutes, with its owner. Each is deleted as by that owner, side by side, each with its own lease; a failure is logged and does not stop the others. An organization without an owner is left alone. | A:377-393; OG:291-313 |
| W2 | Several API processes may sweep: the lease decides, "held" is not logged as an error. | A:358-366 |

## Access

Only the owner. Admins, members, guests, outsiders: O1. The sweep acts in `system_tx` for the recorded owner.

## Transactions and order

Lease → claim → outside work → one transaction per space → last one with the organization. Lock order: `organizations:<user>` → `organization-spaces:<org>` → each space id in the order of the claim. Nobody holds a space lock while asking for an organization lock.

## Build steps

1. `crates/db/src/organization_deletion.rs`: `assert_owner`, `claim`, `release`, `set_claim_time`, `stalled`, `delete_empty(tx, id)`, `first_space(user)`.
2. `row_cascade.rs`: `delete_organization(tx, id)` deletes the one row; no statement on the tables of O9. Extend the schema test of ORG-7 step 3 to `organizationId`.
3. `bins/api/src/organization_deletion.rs`: `delete_organization(&deps, user, org)`, `sweep(deps, stopping)`. The billing and connection steps are calls of a trait `OrganizationDeletionSeams` with the real implementation from those packages and a recording fake in tests.
4. Sweep: first run one hour after the start, then every hour, stopped by the same signal as the other loops in `main.rs`.

## Acceptance tests

1. Organization with two spaces, guests, invitations, a subscription, two connections: after the call no row in the tables of O9 and none of the spaces' (ORG-7 test 1); the audit rows are still there; the other organization of the owner is unchanged; the fakes saw the steps in the order of O5. (O5, O6, O9)
2. Another full member, the last own organization, admin, guest, outsider. (O1, O3)
3. Subscription cancel fails: error, the organization is listed again, nothing deleted. (O7)
4. A machine fails after the cancel: the organization stays hidden, a second call at once works and does not ask for a new claim period. (O7)
5. Stopped attempt (claim 6 minutes old): the sweep finishes it. One 4 minutes old: left alone. Two sweeps at once: one deletes, no error logged. (W1, W2)
6. A space is created while the claim is taken: refused, or deleted with the rest. (O3)
7. A sign-in that never finished leaves a job at its expiry; the job runs when the organization is gone. (O6)
8. Audit row with the name; `activeSpaceId`. (O10, O11)

## Traps

- `releaseOrganizationDeletionClaim` may only be called for a fresh claim of this attempt; a claim that was taken over belongs to an earlier attempt that may have destroyed something.
- `billing_accounts` go with the organization. If trials are not recorded before, the person gets a second one.
- The order "cancel the subscription, then delete" is fixed: after the delete nobody knows the subscription.

## Open points

- If the billing or connection functions do not exist at build time, the package waits. A deletion without them leaves a paid subscription running.
