# ORG-4 · Spaces: create, rename, member list, add a member

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-2, ORG-3 (`own_space.rs`) |
| Grade | **C** (who belongs to a space). Before the run Ari or Opus writes `bins/api/tests/pg_space_members_acceptance.rs`. Deep review after the run |
| Size | 4 procedures; about 600 new lines without tests |
| Files you may create or edit | create `crates/db/src/spaces.rs`, `crates/db/src/space_members.rs`, `bins/api/src/rpc_orgs_pg/spaces.rs`; edit `bins/api/src/rpc_orgs_pg.rs` (three match arms), `bins/api/src/rpc_bts.rs` (the handler of `spaces/create` only), `bins/api/src/store_pg.rs` (remove `create_space` once nothing calls it), `crates/db/src/own_space.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod spaces;` `pub mod space_members;` · `bins/api/src/pg_procedures.rs`: `spaces/rename`, `spaces/members/list`, `spaces/members/add` |

**S** = `packages/db/src/spaces/spaces.ts`, **SM** = `packages/db/src/spaces/space-members.ts`, **RS** = `apps/api/src/routes/spaces.ts`.

## Scope

`/rpc/spaces/create` (exists, incomplete), `/rpc/spaces/rename`, `/rpc/spaces/members/list`, `/rpc/spaces/members/add`.

Not in it: `spaces/list` (ORG-8), invite links (ORG-5), removing and leaving (ORG-6), deleting (ORG-7), `spacePolicy/*` and `spaceSettings/*` (handed over, see README).

## Today in Rust

- `spaces/create` works on PostgreSQL in `bins/api/src/store_pg.rs` `create_space` (3461). Missing there: the member limit, the deletion checks, the readable-name rule, the memory document, the notification preferences, the audit event, the signal; ids have a `space_` prefix instead of a UUID. `home_organization_id` (3511) falls back to the oldest membership; TS does not.
- `rename`, `members/list`, `members/add` are in memory only: `bins/api/src/rpc_orgs.rs` 1384, 1443, 1515.
- Reuse: `names::readable`, `organizations::{home_organization_id, LIVE}` and `rpc_orgs_pg` (ORG-2), `own_space::insert` (ORG-3), `system_tx` (ORG-1).

## Tables

`spaces` (`id`, `organizationId`, `name`, `isDefault`, `createdByUserId`, `createdAt`, `deletingAt`, `pausedAt`), `space_members` (unique `spaceId`+`userId`), `member` (unique `organizationId`+`userId`), `space_invites` (read: `acceptedAt`, `expiresAt`), `organization.name`, `"user"` (`name`, `email`, `image`). Sealed: the memory document written by `own_space::insert`.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| M1 | `create` takes a name of 1 to 60 UTF-16 units after trimming. Unreadable (see ORG-2 B9): 400 `BAD_REQUEST` "Space name must be readable and between 1 and 60 characters". | `packages/contracts/src/spaces/spaces-rpc.ts:23, 31`; S:160-164 |
| M2 | The space is created in the organization of the actor's space, or, if the caller is a guest there, in the oldest live organization they own. The caller no longer belongs to the actor's space: 404 "Resource not found". | S:182-187, 226-238 |
| M3 | The organization's default space is being deleted: 409 `CONFLICT` "Space deletion is already in progress". | S:189-196 |
| M4 | The caller already belongs to 32 spaces of this organization (owned or not, being deleted or not): 400 `BAD_REQUEST` "Space limit reached". | S:23, 197-200 |
| M5 | Written: space (UUID, `isDefault` false, `createdByUserId` = caller), space member `owner`, memory document `MEMORY.md` (scope `user`, text `# Space memory\n\n`), notification preferences. | S:97-138, 201-213 |
| M6 | Answer: `{id, name, isDefault:false, hasContent:false, canRename:true, canDelete:true, botCount:0, bots:[], groups:[], externalConversations:[], botSections:[]}`. `shared` and `hasGuests` are absent. Audit `space.created` (target `space`/id/name); roster signal to the caller. | RS:121-139 |
| M7 | `rename`, `members/list`, `members/add` (and ORG-5, ORG-6, ORG-7) act on `input.spaceId`. First check: the caller has a `space_members` row there, else 404 `NOT_FOUND` "Space not found". Second: that space is not paused, else 403 `SPACE_PAUSED` "This space is paused". | RS:55-68 |
| M8 | `rename`: the target must be in the same organization as the actor's space, else 404 "Space not found". The caller's role there is exactly `owner`, else 403 "Only the space owner can rename it". The space is being deleted: 409 "Space deletion is already in progress". Name rule M1. The organization's name does not change. | S:333-369, 944-963 |
| M9 | Audit `space.renamed` (target `space`/id/new name); signal to the space and the caller. Answer `{id, name}`. | RS:151-157 |
| M10 | `members/list` for a member who is not the owner: `{spaceName, members, canManage:false, openInvites:0}`, without `addable` and `organizationName`. | SM:152-153 |
| M11 | `members`: `userId, name, email, image, role, guest`. `role` = `owner` or `member`; `guest` = their organization role is `guest`. Owner first, then by `createdAt`, `id`. | SM:126-151 |
| M12 | For the owner also: `openInvites` = links not accepted and not expired; `addable` = non-guest members of the organization who are not in the space, by `createdAt`, `id` (`userId, name, email, image`); `organizationName`. An owner who is only a guest of the organization gets an empty `addable`. | SM:154-181 |
| M13 | `members/add`: only the space owner, else 403 `FORBIDDEN` "Only the space owner can do that". The space is being deleted: 404 "Space not found". | SM:192-200, 32-38 |
| M14 | Both people must be non-guest members of the space's organization: the caller a guest → M13's 403; the other person not a member or a guest → 404 "Member not found". | SM:203-213 |
| M15 | Already in the space: `{ok:true}`, nothing changes, no audit. | SM:214-218; RS:203 |
| M16 | The person belongs to 32 spaces of this organization: 400 "Space limit reached". | SM:219-222 |
| M17 | Otherwise one row with role `member`; audit `space.member.added` (target `user`/id); roster signal to the space, the caller and the person added. `{ok:true}`. | SM:223-235; RS:203-210 |

## Access

| Procedure | Who | Otherwise |
|---|---|---|
| `create` | any signed-in member of the actor's space | M2 |
| `rename` | owner of the space, same organization as the actor's space | M7, M8 |
| `members/list` | any member of the space, guests included | M7 |
| `members/add` | space owner who is a full member | M13, M14 |

Emails of other people in `addable` are shown only under M12.

## Transactions and order

1. `create`: `SERIALIZABLE`, three attempts → home organization → lock name `organization-spaces:<organizationId>` → M3 → M4 → rows → commit.
2. `rename`: `SERIALIZABLE`, three attempts → lock name `<spaceId>` (the bare id) → checks → update → commit.
3. `add`: `READ COMMITTED` → lock name `<spaceId>` → owner → space → the two `member` rows `ORDER BY "userId" FOR UPDATE` → count → insert → commit.
4. Audit and signals after the commit.

The lock on the bare space id is the one that creating bots and groups, deletion, handing over and pausing take. Always take it before any row of that space, and after the organization locks.

## Build steps

1. `crates/db/src/spaces.rs`: `pub async fn create_for_member(pool, NewSpace { user_id, current_space_id, name }, seal) -> Result<CreatedSpace { id, name, organization_id }, SpaceError>` = M1 to M5 with lock and retry, without audit and signal. **The tool `create_space` (TOOL-25) calls the same function**; its refusals are `SpaceError::{Name, LimitReached, BeingDeleted, NotFound}`, whose `Display` is the text of the rule. `pub async fn lock_space(tx, space_id)`, `pub async fn member_scope(conn, space_id, user_id) -> Result<SpaceState, SpaceError>` (M7), `rename`, `fallback_space(conn, user_id, except) -> Option<String>` (S:244-262; used by ORG-6 and ORG-7), `pub const MAX_SPACES_PER_MEMBER: i64 = 32`.
2. `crates/db/src/space_members.rs`: `require_owner(tx, space_id, user_id)`, `list`, `add -> bool`.
3. `rpc_orgs_pg/spaces.rs`: the handlers. `asMemberOf` is one function `scoped(state, actor, space_id)` returning a `Tenant` for the **named** space; ORG-5, 6 and 7 reuse it.
4. `rpc_bts.rs`: `spaces/create` calls the new function in PostgreSQL mode. The existing tests of `spaces/create` pass unchanged (they check fields, not the id prefix; if one checks the prefix, stop and report).

## Acceptance tests

1. Create in the own organization: all rows of M5, exact answer of M6, visible after `restart()`, memory document opens. (M5, M6)
2. Create while the actor's space is one where the caller is a guest: the new space is in their own organization. (M2)
3. 31 spaces then two creates at once: one works, one gives M4, 32 rows. (M4)
4. Default space with `deletingAt`: M3. (M3)
5. Rename as owner, member, guest, outsider, former member; the space of another own organization; a space being deleted; a paused space. Exact answers, no change. (M7 to M9)
6. Member list as member and as owner; a guest is flagged; an expired and a used link do not count. (M10 to M12)
7. Add a full member, a guest of the organization, a stranger, someone already there. (M13 to M17)
8. Add while a second transaction sets the person's role to `guest` and has not committed: the add waits, then gives "Member not found". (M14)
9. Signals: after `add` the topics `roster-space:<space>`, `roster-user:<caller>`, `roster-user:<added>`. (M17)
10. Signed out: 401 for all four.

## Traps

- "Space not found" (M7, M8) and "Resource not found" (M2) are different texts for different cases. Do not merge them.
- `rename` compares the role with the exact text `owner`; `add` and `list` use the comma rule. No stored space role is a list, so `space_owner_role_sql!` is right for all.
- The 32 counts memberships in **one organization**, not in all.
- A guest who owns a space is someone whose removal has not finished: they may not add anyone.

## Open points

- `/rpc/spaces/get` exists in Rust and in the procedure list but not in TS. It stays as it is; nothing here depends on it.
