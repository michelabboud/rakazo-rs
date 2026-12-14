# ORG-6 · Someone leaves or is removed: space, organization, hand-over

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-2, ORG-4, ORG-34 (`run_teardown`, `run_stop`), TOOL-8 (`run_followup`: the run for messages nobody took), ORG-22 (`member_computers`), MTG-5 and MTG-8 (two calls) |
| Grade | **C** (people lose access, content and credentials change hands). Before the run Ari or Opus writes `bins/api/tests/pg_departures_acceptance.rs` with every case below. Deep review after the run, plus a second read of P6 to P15 by someone who did not write it |
| Size | 3 procedures; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/departures.rs`, `crates/db/src/departures/handover.rs`, `crates/db/src/departures/rehome.rs`, `bins/api/src/departure_effects.rs`, `bins/api/src/rpc_orgs_pg/departures.rs`; edit `bins/api/src/rpc_orgs_pg.rs` (three match arms), `crates/db/src/organization_members.rs` (`revoke`, `forget_revoked`) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod departures;` · `bins/api/src/lib.rs`: `mod departure_effects;` · `bins/api/src/pg_procedures.rs`: the three procedures |

**SM** = `packages/db/src/spaces/space-members.ts`, **OM** = `packages/db/src/spaces/organization-members.ts`, **S** = `packages/db/src/spaces/spaces.ts`, **RS** = `apps/api/src/routes/spaces.ts`, **RO** = `apps/api/src/routes/organizations.ts`, **D** = `apps/api/src/spaces/space-departure.ts`.

## Scope

`/rpc/spaces/members/remove`, `/rpc/spaces/members/leave`, `/rpc/organizations/members/remove`, and the function `departures::depart` that account deletion and deactivation (account area) and the directory (ORG-20) call.

Not in it: deleting a space (ORG-7), the role change `members/setRole` (ORG-2), choosing which spaces an account deletion takes along (account area).

## Today in Rust

In memory only: `bins/api/src/rpc_orgs.rs` (`spaces/members/remove`, `leave`, `organizations/members/remove`); they move nothing. Reuse: `spaces::{lock_space, fallback_space}`, `space_members::require_owner`, `organization_members::{lock, require_manager, cancel_invitations_by}`, `run_teardown::cancel_runs`, `append_cancellation_event`, `member_computers::retire`.

## Tables

Moved or deleted: see P8 to P14. The rows of P14 go with `space_members` by foreign key. Deleting a `member` row removes all `space_members` of that person in that organization.

## Behaviour

### Who, and which answer

| Id | Rule | TS file:line |
|---|---|---|
| L1 | `spaces/members/remove`: space of `input.spaceId` as ORG-4 M7. The caller is not its owner: 403 `FORBIDDEN` "Only the space owner can do that". The person is not in the space: 404 "Member not found". The person is an owner, the caller included: 400 `BAD_REQUEST` "The space owner cannot be removed". `{ok:true}`. Audit `space.member.removed` (target `user`/id). | SM:32-51, 240-259, 476-480; RS:213-234 |
| L2 | `spaces/members/leave`: not in the space: 404 "Member not found" (the check of ORG-4 M7 comes first and says "Space not found"). An owner: 400 "The space owner cannot leave; delete the space instead". | SM:53-58, 262-271, 482 |
| L3 | Answer of `leave`: `{ok:true, activeSpaceId}`: the actor's space; if that was the space left, the fallback of S:244-262 (own default space, else oldest owned, else oldest, none being deleted). None: 404 `NOT_FOUND`. Audit `space.member.left`. | RS:235-258; S:244-262 |
| O1 | `organizations/members/remove`, first transaction: lock name `organization-members:<org>` → the caller manages the organization, else ORG-2's refusal → the caller names themselves: the same refusal → person not a member: ORG-2's "not found" → person is an owner: ORG-2's "owner cannot be changed". | OM:788-803 |
| O2 | Then their role becomes `guest`, the invitations they sent are cancelled, and the open ones to their address (normalized). | OM:804-828 |
| O3 | After that commit: seat count (BIL-9 `sync_seats`, failure only logged); then for each of their spaces in this organization, oldest first, one departure (P1 on) with hand-over to the remover, each with its after-effects before the next begins, and a roster signal for the space. "Member not found" in one space: skip it. | RO:163-185; SM:390-418 |
| O4 | Last: the `member` row goes if the role is still `guest` and no space of the organization is left. If they are a full member again by then, no audit; else audit `organization.member.removed`. | RO:186-202; OM:833-845 |
| O5 | The organization signal goes to all members and the removed person, also when a step after O2 failed. The error is returned; calling again finishes the rest (the person is found as `guest`). | RO:203-206; OM:785-787 |

### The departure (one `SERIALIZABLE` transaction with three attempts, in `system_tx`)

| Id | Rule | TS file:line |
|---|---|---|
| P1 | Lock the space. Read the departing row with its organization role, and the others by `createdAt`, `id`. No row: "Member not found". In an organization removal, a person who is not `guest` any more: the same (they joined again and stay). | SM:447-474 |
| P2 | For `remove`: the remover is checked again in the locked rows: still an owner of the space, else L1's 403. For a deactivation: user row `FOR SHARE`, `deactivatedAt` null → stop. | SM:448-480 |
| P3 | The *new owner* is the first other owner. In an organization removal a co-owner who is not `guest` is preferred. | SM:483-489 |
| P4 | Hand-over, only with that option and only if the departing person is an owner: no other owner → the oldest member who is not `guest` in the organization becomes `owner`. None → in an organization removal the remover takes it: their `member` row `FOR SHARE`, still a manager, else ORG-2's refusal; the space is renamed to the departing person's readable name cut to 60 (unless empty); their space row is inserted or set to `owner`. Otherwise nobody: "The space owner cannot leave; delete the space instead". | SM:329-382, 490-500 |
| P5 | Without hand-over and without another owner: "The space owner cannot be removed". | SM:500 |
| P6 | Their active runs in the space end (`run_teardown`), with a `run.cancelled` event for each and the progress events deleted. Their unread follow-ups (`steering_messages`) in the space go. For every conversation and bot of a cancelled run: follow-ups of other people start a run now (`run_followup`, TOOL-8). | SM:502-545 |
| P7 | Sections: one with the same name at the new owner takes over the bots and groups, and goes; others change `userId` and get the next positions after the owner's last. | SM:687-722 |
| P8 | To the new owner, only the column `userId`: bots; threads except the person's private ones (`memberUserId` not null); groups. | SM:548-555 |
| P9 | Computers whose screen the person holds (`controlHolder` = `user` and they are `controlUserId`, or that is null and they are `userId`): `controlLeaseExpiresAt` now, `controlUserId` = them. **Before** computers change hands. | SM:556-572; `packages/db/src/computers/computers.ts:60-62` |
| P10 | Member computers of the person: retired (ORG-22 D8). Other computers: `userId` = new owner. The team computer found by `team:<space>:<person>`: if the person was an owner and the new owner has none, key `team:<space>:<new owner>`, else `transferred:<computer id>`. Home keys never change. | SM:573-601 |
| P11 | Routines of the person's private chats stay theirs and stop: `active` false, `nextRunAt` null, `resumeOnRestore` false. All others of theirs: the same, and `userId` = new owner, `watchState` null, `accountFailures` 0. The trigger `routines_clear_items_on_transfer` empties `routine_items` and switches `rememberItems` off when `userId` changes. | SM:602-620 |
| P12 | Deleted, with `spaceId` and `userId`: `bot_secrets`, `vault_credentials` (of this space only; the account's own vault stays), `bot_mcp_servers` (theirs, or of their servers). Then P13. Then `capability_installs`, `mcp_servers`, `agent_skills`, `mcp_server_spaces`, `capability_install_spaces`, `agent_skill_spaces`, `vault_credential_bots`, `mcp_oauth_sessions`, `model_oauth_sessions`, `connections`, `messaging_identities`, `messaging_link_codes`, `messaging_installations`, `messaging_install_sessions`, `action_approval_rules` (by `createdByUserId`), `action_auto_review_preferences`, `notification_preferences`, `secrets`, and their unused `space_invites`. `vault_credential_limits` stay. | SM:622-655 |
| P13 | Before that, servers, skills and plugins made here and available elsewhere move: target = a chosen space not being deleted (smallest id), or for "available everywhere" the fallback space. If the target has a server with that slug or a skill with that name (any case) of the same person, it stays and goes. A plugin moves as one with its servers and skills. The availability row for the target goes. | S:632-710 |
| P14 | The `space_members` row goes; the database takes with it `ai_data_consents`, `ai_data_declines`, `space_model_preferences`, `space_model_role_choices`, `space_voice_preferences`, `space_setting_overrides`, `thread_reads` of that person in that space. A trigger marks their calendar connection as `disconnecting`; the call at the provider is E1's. | SM:656-658 |
| P15 | Their `member` row goes if its role is `guest` and no space of that organization is left. | SM:659-667 |

### After the commit (failures are logged, the answer stays)

| Id | Rule | TS file:line |
|---|---|---|
| E1 | Thread signals of the newest `run.cancelled` per thread; signal `routines` of the space; `stop_runs`; expire the screens of P9 (the function behind `computer.control-expire`); delete retired computers (ORG-22 D10); jobs for the runs of P6; side by side with all that: `disconnect_scope(space, person)` of MTG-8 and `stop_for_departed_member` of MTG-5. | D:19-68 |

## Access

| Call | Who | Otherwise |
|---|---|---|
| `spaces/members/remove` | owner of the space | L1 |
| `spaces/members/leave` | every member who is not an owner, guests included | L2 |
| `organizations/members/remove` | owner or admin of the organization, as ORG-2 | O1 |

## Transactions and order

Space lock → `user` → `space_members` → `member` → threads (by id) → runs → the rest in the order of the table. Organization lock and space lock are never held together: O1 and O2 commit first. A conflict repeats the whole departure; nothing outside the database has happened by then.

## Build steps

1. `departures.rs`: `pub struct Departing<'a> { space_id, user_id, kind: DepartureKind<'a> }`, `pub enum DepartureKind<'a> { Removed { by: &'a str }, Left, OrganizationRemoval { by: &'a str }, AccountDeleted, Deactivated }`, `pub async fn depart(pool, &Departing) -> Result<Departure, DepartureError>`. Map the options of SM:428-441 to the five kinds in one table in the module comment.
2. `handover.rs` (P3 to P5), `rehome.rs` (P13; ORG-7 uses it).
3. `organization_members.rs`: `revoke`, `forget_revoked`.
4. `departure_effects.rs`: `after_departure(&TeardownDeps, space_id, person, Departure)`.
5. A test that reads the columns of the migrated database from `information_schema` and fails when a table has both `spaceId` and `userId` and is named neither in P6 to P14 nor in `const UNTOUCHED: &[(&str, &str)]` (table, reason).

## Acceptance tests

1. Remove a member with one row in every table of P6 to P14: exact end state, table by table, the triggers' work included (`routine_items` empty, calendar connection `disconnecting`); a third member's rows unchanged. (P6 to P15)
2. The removed person: every procedure of the space answers as for an outsider, their private chat is not readable by the new owner, their account vault still works in another space. (P8, P12)
3. Their running run ends, its computer was released, a follow-up of a colleague in the same chat becomes a queued run, theirs does not. (P6, E1)
4. Sections merge by name; order of positions. (P7)
5. Team computer: departing owner with and without one at the new owner; departing member. (P10)
6. A server, a skill and a plugin available in another space move; with a name clash they go. (P13)
7. Leave: guest of one space → the `member` row goes too; full member → stays. `activeSpaceId` for the space left and for another one; last space → 404. (L2, L3, P15)
8. Organization removal of an owner of two spaces: one has another full member, the other only guests: the first goes to the member, the second to the remover, renamed. (O1 to O5, P4)
9. The same with an error injected in the second space: O5's signal was sent, the person is `guest` and can open neither space through the organization; a second call finishes. (O5)
10. The person accepts a new invitation between O2 and O3: they keep their spaces, no audit. (P1, O4)
11. Two owners remove each other at the same time; a removal and a role change of the remover at the same time. (P2, P4)
12. Wrong people for all three calls: member, guest, outsider, former member, signed out, owner on themselves. (L1, L2, O1)

## Traps

- P9 before P10. After the change of hands the old holder cannot be found.
- P13 before the deletes of P12 that follow it.
- `bot_mcp_servers` is deleted before the servers move.
- The audit and the answer come from the first commit; nothing in E1 may turn a done removal into an error.
- The person keeps `user`-scoped things: account vault, API keys, devices. Do not delete by `userId` alone anywhere.

- The trigger only marks the calendar; the job it would write belongs to TS. Without `disconnect_scope` the connection stays marked for ever.

## Open points

- Messages that the person wrote stay under their name. TS does not change them.
