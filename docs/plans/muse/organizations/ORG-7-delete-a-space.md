# ORG-7 · Delete a space with everything in it

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases), ORG-4, ORG-6 (`departures/rehome.rs`), ORG-10 (`row_cascade`), ORG-34, ORG-22 (`destroy_bot`), MTG-8 (`disconnect_scope`). Billing: one statement, D9 |
| Grade | **C** (irreversible, whole spaces). Before the run Ari or Opus writes `bins/api/tests/pg_space_deletion_acceptance.rs`. Deep review after the run |
| Size | 1 procedure; about 800 new lines without tests |
| Files you may create or edit | create `crates/db/src/space_deletion.rs`, `bins/api/src/space_deletion.rs`, `bins/api/src/rpc_orgs_pg/deletion.rs`; edit `crates/db/src/row_cascade.rs`, `bins/api/src/rpc_orgs_pg.rs` (one match arm) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod space_deletion;` · `bins/api/src/lib.rs`: `mod space_deletion;` · `bins/api/src/pg_procedures.rs`: `spaces/remove` |

**S** = `packages/db/src/spaces/spaces.ts`, **SD** = `apps/api/src/spaces/space-deletion.ts`, **RS** = `apps/api/src/routes/spaces.ts`, **N** = `apps/api/src/spaces/name-claims.ts`.

## Scope

`/rpc/spaces/remove`; the claim, the teardown and the final delete as functions that ORG-21 and account deletion (account area) use.

Not in it: deleting an organization or an account; pausing a space.

## Today in Rust

In memory only (`bins/api/src/rpc_orgs.rs`, `spaces/remove`). `create_space`, bots, groups and routines already refuse work in a space whose `deletingAt` is set, if they go through the space lock (ORG-4, ORG-9) or the membership check of T6; step 5 verifies that.

## Tables

`spaces`: `deletingAt`, `deletionClaimId`, `deletionAttemptId`. Deleting the row in `spaces` removes everything that refers to it, and the trigger `shred_space_keys` its keys (`<id>` and `vault:<id>`). By hand: `rakazo_runs.space_id`, the jobs of these runs, share secrets. `audit_events`, `security_events`, the billing audit and other rows without a foreign key to the space stay, as in TS.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| D1 | *May be deleted*, in this order: the target is a space of the caller in the organization of the actor's space, else 404 "Space not found" (ORG-4 M7, M8); the caller's role is exactly `owner`, else 403 `FORBIDDEN` "Only the space owner can delete it"; not the default space, else 400 `BAD_REQUEST` "The default space cannot be deleted"; the caller belongs to more than one space of this organization, else 400 "The last remaining space cannot be deleted". | S:16-79, 372-389 |
| D2 | D1 is checked before any lease is taken, again when claiming, again when deleting. | SD:109-110; S:408, 582 |
| D3 | One attempt at a time: lease `space-deletion:<spaceId>` of 5 minutes. Held or lost: 409 "Space deletion is already in progress". | SD:227-248; S:81 |
| D4 | Claim: space lock → D1 → `UPDATE` where `deletingAt` is null or older than 5 minutes, setting `deletingAt` now and `deletionClaimId` = a new UUID. No row: D3's answer. `recovered` = `deletingAt` was set before. Use MTG-1's `with_lease(pool, key, LeaseOptions::new(ttl).on_renew(…), work)` so each renewal sets `deletingAt` now for this claim and an owner caller; if that finds no row and the space still exists, the hook returns `Ok(false)` (attempt lost). | S:399-427, 467-480; SD:127-132 |
| D5 | A fresh claim is given back (`deletingAt`, `deletionClaimId` null) when the attempt fails before its first teardown. A recovered claim never, and none after the first teardown began, nor when the lease was lost or a step timed out. Then the space stays claimed; deleting again after 5 minutes goes on from what is left. | SD:121-147, 235-243 |
| D6 | Teardown in this order: calendars (D7) → each bot, archived and other members' too, oldest first, with `destroy_bot(strict, delete_memories)` → each computer that still has a provider reference: destroy (unsaved files are not kept), then in a transaction that checks the lease set `providerRef` null and the state "machine gone", and record the end of its time. Each bot or machine has 120 seconds (`SPACE_TEARDOWN_TIMEOUT_MS`, a positive number); over it the attempt ends and the lease is not renewed. A bot that another attempt removed in the meantime is no error. | SD:40-47, 144-209; S:429-465 |
| D7 | `disconnect_scope(space)`. If a calendar connection of the space is left afterwards: 503 `SERVICE_UNAVAILABLE` "Disconnect meeting calendars before deleting.". This is before the first teardown, so D5 gives the claim back. | SD:68-94, 163-165 |
| D8 | Final transaction: lease held → space lock → the claim is still this one → D1 (for `DeleteFor::Account { user_id }`: this person is the only member who is not `guest`; if another non-guest joined meanwhile, release the claim `deletingAt = null, deletionClaimId = null` and return `None` without deleting the space) → no bot and no computer with a provider reference left (else D3's answer) → share links of pages end (ORG-10 R2) → members' shared tools move out (ORG-6 P13 for every member whose role is not `owner`; before it, the owner's own with N:315-345) → D9 → its worker rows → the space row, which takes the rest with it → `member` rows of this organization with role `guest` and no space left. | S:563-611, 713-719, 877-942; SD:211; N:310-345 |
| D9 | Payments of purchases in the space with status `pending_approval` or `needs_action` and `releasedAt` null get `releasedAt` now. Approved ones stay counted. | `packages/db/src/billing/spending.ts:162-181` |
| D10 | Answer `{ok:true, activeSpaceId}`: the actor's space; if it was the deleted one, the default space among the caller's remaining spaces of the organization, else the oldest. | S:612-618 |
| D11 | After the commit, still under the lease, each on its own and only logged on failure: stored files of artifacts and page images; homes of all computers of the space; share-link tokens in a remote secret store. | SD:213-223 |
| D12 | Audit `space.deleted` with the organization id and the space name given explicitly (the row is gone), target `space`/id/name. Roster signal to the space and the caller. | RS:162-186 |

## Access

Only the owner of the space, from a space of the same organization. Everyone else: D1. Who may not delete never learns whether an attempt is running (D2).

## Transactions and order

Lease → claim (`SERIALIZABLE`) → teardown without a transaction → final delete (`SERIALIZABLE`, three attempts). Lock order in the final delete: lease row → space lock → rows. `chat_group_members.botId` is checked at the commit only; a violation there is a server error, not a conflict to repeat. The request may be cut off by the client: run the work in its own task, so a closed connection does not stop it half way.

## Build steps

1. `crates/db/src/space_deletion.rs`: `assert_deletable`, `claim(pool, …) -> Claim { id, recovered }`, `renew`, `release`, `claimed_bots`, `claimed_computers`, `delete_claimed(pool, …, lease) -> SpaceRemains { active_space_id, artifact_keys, home_keys, share_secrets }`. ORG-21 and account deletion (ACC-25) need `claim_in(tx, space_id, claim_id, sole_member_id, resume, attempt_id)` (S:837-875) and `delete_claimed_in` returning `Option<SpaceFiles>` (`None` when `DeleteFor::Account` finds another non-guest); write the final delete so that all three share one body: `pub enum DeleteFor<'a> { Member { … }, Organization { … }, Account { user_id: &'a str } }`.
2. `row_cascade.rs`: `delete_space(tx, space_id) -> SpaceFiles`: reads artifact keys, page image keys and home keys, ends the page links, deletes the worker rows, then the row in `spaces`.
3. A test on the migrated database lists from `information_schema` every table with a column `spaceId` or `space_id` and from `pg_constraint` those with a cascade to `spaces`, directly or through a parent. The rest must equal `const KEPT: &[(&str, &str)]` (table, reason) plus the worker tables. A later migration that adds a table without a key then fails here.
4. `bins/api/src/space_deletion.rs`: `delete_space(&TeardownDeps, actor, space_id)`.
5. `grep` for every insert into `bots`, `chat_groups`, `routines`, `runs`, `rakazo_runs` and report each one that can commit while `deletingAt` is set.

## Acceptance tests

1. A space with two members, a guest, bots of both, a group, runs, files, a team and a dedicated computer, pages with a link, a vault item, sealed content, a calendar connection: after the call no row in any table that step 3 lists as emptied, no row in `rakazo_runs` and `rakazo_jobs`, no key (the trigger's work), no stored file, no home; the second space of the owner and every row of it are the same as before. (D6, D8, D11)
2. The guest of this space only: `member` row gone; the full member: still there. (D8)
3. Default space, last space, member, outsider, space of another own organization, paused space. Exact answers, nothing claimed. (D1)
4. Two calls at once: one works, one gets 409; no second teardown starts. (D3)
5. Calendar service fails: 503, `deletingAt` null again, everything there. (D5, D7)
6. Machine fails on the second bot: error, the space stays claimed, creating a bot or sending a message in it is refused; after the claim's 5 minutes (moved back in the test) a second call finishes. (D5, D6)
7. A bot is created at the moment of the claim (held lock): it is refused or it is torn down, never left over. (D4, D8)
8. Teardown over the time limit (set to 1 second): the attempt ends, no later step runs. (D6)
9. Deleting the actor's own space: `activeSpaceId` is the default space; deleting another: unchanged. (D10)
10. A plugin of a member available in their other space moves there and works. (D8)
11. A waiting purchase no longer counts against the limit, an approved one does. (D9)
12. Audit row present with organization, name and target after the space is gone. (D12)
13. `delete_claimed_in` with `DeleteFor::Account { user_id }`: deletes the space when only guests remain; if another non-guest joined after `claim_in`, clears `deletingAt`/`deletionClaimId`, leaves the space intact, and returns `None`. (D8)

## Traps

- `lock_space` uses the bare id; the lease is a row in `leases`. Both are needed.
- Never release the claim after the first teardown, whatever the error was.
- Once the space row is gone, nothing tells which files and homes it had. Read their names in the same transaction, before the delete.
- Artifacts are stored below `<DATA_DIR>/artifacts/<spaceId>`; delete the named keys and then the empty folder, never the folder with its content.

## Open points

None.
