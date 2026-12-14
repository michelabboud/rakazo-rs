# ORG-2 · Organizations: list, create, rename, members, roles, allowed domains

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 |
| Grade | **C** (roles). Before the run Ari or Opus writes `bins/api/tests/pg_organizations_acceptance.rs`. Deep review after the run |
| Size | 7 procedures; about 1,050 new lines without tests |
| Files you may create or edit | create `crates/db/src/organizations.rs`, `crates/db/src/organization_members.rs`, `crates/db/src/home_rows.rs`, `bins/api/src/rpc_orgs_pg.rs`, `bins/api/src/rpc_orgs_pg/organizations.rs`, `bins/api/src/names.rs`; edit `bins/api/src/rpc_orgs.rs` (only `pub fn router_pg`), `bins/api/src/auth_home_pg.rs` (only to call the moved row writer) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod organizations;` `pub mod organization_members;` `pub mod home_rows;` · `bins/api/src/lib.rs`: `mod rpc_orgs_pg;` `mod names;` · `bins/api/src/app.rs`: `.merge(crate::rpc_orgs::router())` becomes a choice between `router()` (memory) and `rpc_orgs_pg::router(OrgsPg { … })` (PostgreSQL) · `bins/api/src/pg_procedures.rs`: the seven procedures |

**M** = `packages/db/src/spaces/organization-members.ts`, **O** = `packages/db/src/spaces/organizations.ts`, **R** = `apps/api/src/routes/organizations.ts`, **K** = `packages/contracts/src/spaces/`.

## Scope

`/rpc/organizations/list`, `create`, `rename`, `members/list`, `members/setRole`, `members/addAllowedDomain`, `members/removeAllowedDomain`.

Also the PostgreSQL mount for all routes of `rpc_orgs.rs`, so that ORG-3 to ORG-7 and ORG-18 only add one match arm each.

Not in it: invitations (ORG-3), removing a member (ORG-6), deleting an organization (ORG-21), organization logins (ORG-18), `spaces/*` (ORG-4 to ORG-8).

## Today in Rust

- `bins/api/src/rpc_orgs.rs`: all answers come from the process-wide `OrgsStore`. Its DTOs and messages are a good comparison; its `valid_name` (498) is **not** the TS rule (it calls any hex text of 16 characters unreadable).
- Reuse: `rakazo_auth::social::display_name` (port of the TS name rule), contract types in `rakazo_contracts` (`OrganizationList`, `OrganizationMembers`, `OrganizationRole`), `normalize_allowed_domain` and `email_matches_domains` in `rpc_orgs.rs` (546, 557; correct: move nothing, make them `pub(crate)`).
- `bins/api/src/auth_home_pg.rs` `create_home_rows` (137) writes member, space, space member, sealed first memory document and notification preferences of a personal organization. An extra organization needs the same rows.

## Tables

`organization` (`id`, `name`, `slug` unique, `createdAt`, `allowedDomains` text[]), `member` (`id`, `organizationId`, `userId`, `role`, `createdAt`; unique organization+user), `spaces` (`id`, `organizationId`, `name`, `isDefault`, `createdByUserId`, `createdAt`, `deletingAt`), `space_members` (`id`, `spaceId`, `organizationId`, `userId`, `role`, `createdAt`; unique space+user), `memory_documents`, `notification_preferences`, `invitation` (read; `status`, `expiresAt`, `inviterId`), `"user"` (`name`, `email`, `image`), `thread_reads`, `threads`, `bots`, `chat_groups`, `chat_group_members`, `billing_accounts` and the tables of B4 (read).

Sealed: `memory_documents.content` (as in `create_home_memory`).

## Behaviour

**Words used in the ORG packages.** *Live organization*: it has a space with `isDefault` and `deletingAt` null (`packages/db/src/billing/billing.ts:424-426`). *Guest*: `member.role = 'guest'`. *Owner*: the comma-separated role contains `owner`. *Shown role*: `owner`, else `admin` if a part is exactly `admin`, else `member` (M:145-148). *Manager*: shown role owner or admin of a live organization and not a guest.

| Id | Rule | TS file:line |
|---|---|---|
| B1 | `list` has no input. It returns the live organizations where the caller is a member and not a guest, ordered by organization `createdAt`, then `id`. | O:90-99 |
| B2 | `activeOrganizationId`: the organization of the actor's space, or, if the caller is a guest there, the oldest live organization they own. No membership in the actor's space: 404 `NOT_FOUND` "Resource not found". | O:88; `packages/db/src/spaces/spaces.ts:226-238` |
| B3 | The caller's untouched sign-up organization is left out of the list, unless it is the active one. | O:112-114 |
| B4 | *Untouched sign-up organization*: live; `slug` = `user-` + first 12 characters of the user id; the caller is its only member; no `invitation` row of any status; no `billing_accounts` row, or one with `subscriptionId` and `paidAt` null; no row with this organization id in `connections`, `organization_model_connections`, `mcp_servers`, `secrets`, `agent_skills`, `capability_installs`; every space is the default one and has no thread with `nextMessageSeq > 0`, no bot, no chat group, no connection and no `space_invites` row. It is hidden only if the caller is a non-guest member of another live organization. | `packages/db/src/spaces/personal-organization.ts:10-34, 40-59`; `packages/db/src/account/bootstrap-user.ts:96-98` |
| B5 | `defaultSpaceId`: the organization's default space if the caller belongs to it; else the first space there they own; else the first space there they belong to; else the default space's id. "First" = `space_members.createdAt`, then `id`. Spaces being deleted do not count as memberships. | O:100-109, 133-138 |
| B6 | `role` = shown role; `canManage` = role is `owner`. `memberCount` = members that are not guests. | O:115-123, 129, 139-141 |
| B7 | `spaceIds`: the caller's spaces in this organization, in the order of B5. Spaces where the caller is a guest are listed under the **active** organization instead of their own. | O:145-151 |
| B8 | `hasUnread`: one of the caller's spaces in it (not being deleted) has a thread with the caller's `thread_reads.unread`, not snoozed beyond now, not from an outside messenger (`externalConversationId` null), that the inbox lists: shared thread of an active shared bot; or the caller's own thread of an active private bot; or thread of an active group with at least 2 active bots. | O:110, 142; `packages/db/src/threads/unread-inbox-chats.ts:8-25, 55-69` |
| B9 | Names (`create`, `rename`): the contract trims and requires 1 to 60 UTF-16 units, otherwise the generic validation answer. A name without any letter or digit, or one that looks like a generated id (`display_name` returns the fallback), gives 400 `BAD_REQUEST` "Organization name must be readable and between 1 and 60 characters". | `K/spaces-rpc.ts:23`; `packages/db/src/spaces/spaces.ts:160-164`; R:75-78, 305-309; `packages/core/src/bots/display-name.ts:5-25` |
| B10 | `create`: the caller may own at most 10 live organizations; the eleventh: 400 `BAD_REQUEST` "You can have up to 10 organizations.". Nothing else limits who may create. | O:22-29, 63-66 |
| B11 | `create` writes: organization (new UUID, slug `org-<another UUID>`), member with role `owner`, default space with **the same id** and name as the organization, space member with role `owner`, memory document `MEMORY.md` (scope `user`, text `# Space memory\n\nPreferences and context kept within this space live here.\n`), notification preference. Answer `{id, name, defaultSpaceId}` with `defaultSpaceId = id`. | O:54-76; `packages/db/src/account/bootstrap-user.ts:19-93` |
| B12 | `create` then records the audit event `organization.created` (organization id, target `organization`/id/name). `rename` records `organization.renamed` the same way. | R:79-84, 101-106 |
| B13 | `rename`: only the owner of a live organization; anyone else, and an unknown id: 404 `NOT_FOUND` "Resource not found". The default space keeps its own name. Answer `{id, name}`. | O:157-172 |
| B14 | `members/list`: any non-guest member of a live organization. Others: 404 "Resource not found". | M:203-204 |
| B15 | Members listed: everyone who is not a guest, **and** a guest who still owns a space in the organization (a removal that did not finish). Order: owner, admin, member; inside a role `member.createdAt`, then `id`. Fields `userId, name, email, image, role, manageable, roleChangeable`. | M:206-223, 240-254 |
| B16 | `manageable`: the caller manages, the person is not the owner and not the caller. `roleChangeable`: `manageable` and the person is not a guest. | M:244-251 |
| B17 | `invitations`: for a manager the rows with status `pending` and `expiresAt` in the future, by `createdAt`; for a plain member an empty list. Fields `id, email, url, expiresAt`; `url` = web origin + `/join/<id>`. `canManage`, `allowedDomains` as stored. | M:224-239, 255; R:33-35, 117-125 |
| B18 | `setRole` takes `admin` or `member` (contract). The caller must be a manager: a plain member gets 403 `FORBIDDEN` "Only the organization's owner and admins can do that", a non-member 404 "Resource not found". | `K/spaces-rpc.ts:86-94`; M:171-180, 756 |
| B19 | Target not a non-guest member: 404 `NOT_FOUND` "Member not found". Target is the owner: 400 `BAD_REQUEST` "The organization's owner cannot be removed or given another role". A manager may change their own role. | M:757-759 |
| B20 | Changing to `member` also sets every pending invitation the person sent in this organization to `canceled`. | M:767, 772-780 |
| B21 | `setRole` records `organization.member.role_changed` (target `user`/id, label = new role) and sends the organization signal. Answer `{ok:true}`. | R:136-143 |
| B22 | Domain input: text up to 300 characters (contract). It is trimmed, lowercased and loses one leading `@`. Valid: at most 200 characters, at least two labels of 1 to 63 characters `a-z0-9-` that do not start or end with `-`, and not `messaging.invalid`. Invalid on `addAllowedDomain`: 400, code `INVALID_ALLOWED_DOMAIN`, message "Enter a domain such as example.com". | `packages/core/src/account/organization-domains.ts:6-20`; M:311-312 and the error class in M:34-142 |
| B23 | At most 20 domains; the 21st new one: same code, message "Add at most 20 allowed domains". A domain that is there already changes nothing. New ones go to the end. | `organization-domains.ts:4`; M:313-318 |
| B24 | `removeAllowedDomain` with a text that is not a valid domain removes a stored entry that equals the trimmed, lowercased text. Not stored: nothing changes. | M:326-330 |
| B25 | A real change records `organization.allowed_domains.updated` **in the same transaction** (target `organization`/id, metadata `operation` `add`/`remove`, `domain`, `domains` = new count) and afterwards sends the organization signal. No change: neither. Answer always `{allowedDomains}`. Members and open invitations stay. | M:283-294; R:48-56 |

## Access

All seven need a session; the paused check of the actor's space applies (a paused space answers 403 `SPACE_PAUSED` for everything except `spaces/list`; `apps/api/src/routes/context.ts:695-702`). Which organization is meant comes from the input, not from the actor's space: check the caller's `member` row of **that** organization in SQL. A non-member never learns that an organization exists.

## Transactions and order

Every transaction is `system_tx::begin` (organizations cross spaces); every statement names the caller or the organization.

1. `create`: lock name `organizations:<userId>` → count owned → insert in the order organization, member, space, space member → `set_tenant` to the new space → memory document, preference → commit → audit → signals (sent by ACC-1's middleware, not here). Three attempts on a conflict. The member goes in **before** the space: a TS database adds every new member to an existing default space by trigger, and the later insert would collide.
2. `setRole` and the domain calls: lock name `organization-members:<organizationId>` first, then check the caller, then write.
3. `rename`: one `UPDATE … WHERE` with the owner condition.
4. `list`: several reads, no lock. Do them in one `REPEATABLE READ` transaction or in one connection; TS reads them separately.

## Build steps

1. `bins/api/src/names.rs`: `pub(crate) fn readable(raw: &str) -> Option<String>` (trim as `rpc_pg::trim`, 1 to 60 UTF-16 units, `display_name` not the fallback). Tests: `"!!!"`, a UUID, `"a1b2c3d4e5f60718"` (readable, see Traps), 61 units, an emoji next to a letter.
2. `crates/db/src/home_rows.rs`: move the body of `create_home_rows` and `create_home_memory` here as `pub async fn insert(tx, HomeRows { organization_id, user_id, name, now, memory_text }, seal: &HomeSeal) -> Result<(), sqlx::Error>`, with the sealing passed in so the crate keeps its dependencies as they are. If `crates/db` cannot reach `rakazo_auth`, leave the file out, keep the code where it is and make it `pub(crate)` with a `name` and `organization_id` parameter. `auth_home_pg` tests must pass unchanged.
3. `organizations.rs`: `pub struct Organizations { pool }` with `list(user_id, space_id)`, `create(user_id, name, …)`, `rename(user_id, organization_id, name)`, `home_organization_id(tx, user_id, space_id)`, `owned_organization_id(tx, user_id)`, `hidden_personal_id(tx, user_id)`; `pub const LIVE_ORGANIZATION_SQL` as a macro `live_organization_sql!("o.id")`.
4. `organization_members.rs`: `lock(tx, org)`, `role(tx, org, user) -> Option<ShownRole>`, `require_manager(tx, org, user) -> Result<ShownRole, OrgError>`, `list`, `set_role`, `change_domain(op)`, `cancel_invitations_by(tx, org, user)`. `pub enum OrgError { NotFound, AdminRequired, MemberNotFound, OwnerUnchangeable, InvalidDomain { too_many: bool }, Limit, …, Database }`; ORG-3 adds variants.
5. `rpc_orgs_pg.rs`: `pub(crate) struct OrgsPg { pool, web_origin, mail: Option<…>, recipient_key, … }`, `pub(crate) fn router(state: OrgsPg) -> Router` that mounts **all 28 routes** of `rpc_orgs::build_router`, and `async fn dispatch(state, actor, path, input)` with one `match path`. A path without an arm answers exactly what `pg_procedures.rs` answers for a procedure that is not connected; it never reaches `OrgsStore`. One `fn org_error(OrgError) -> RpcError` holds the messages.
6. `app.rs`: PostgreSQL mode mounts `rpc_orgs_pg::router`. Check: a test posts to all 28 paths in PostgreSQL mode with an unconnected database and gets 503 or "not connected", never a seeded organization name.

## Acceptance tests

`bins/api/tests/pg_organizations_acceptance.rs`, fixture `support::with_area`.

1. Create "Studio": rows of B11 with equal ids; `list` shows both; after `restart()` the same; the new space opens with the actor bound to it; its memory document opens with the key ring. (B1, B5, B6, B11)
2. Ten owned organizations: the next gives the message of B10 and adds no row of any kind. Two creates at the same time with nine owned: exactly one succeeds. (B10)
3. Names: 60 and 61 units, spaces around, `"   "`, `"---"`, a UUID. (B9)
4. A guest of the actor's space: `activeOrganizationId` is their own organization and the shared space id is listed under it. (B2, B7)
5. Untouched sign-up organization with a second membership: hidden; visible again after one message, one bot, one canceled invitation, one invite link, or when active. One assertion for each. (B3, B4)
6. `hasUnread`: an unread private thread of **another** member, an archived bot, a snoozed thread, a group with one active bot and an outside conversation do not count; an unread shared thread does. (B8)
7. Owner, admin, member, guest and outsider call `members/list`, `setRole`, `rename`, `addAllowedDomain`: exact answer of each. (B13, B14, B18)
8. Order and flags of the member list with owner, two admins, one member, one unfinished removal. (B15, B16)
9. Pending, expired, canceled and accepted invitations: a manager sees only the pending one with its link, a member none. (B17)
10. Admin demotes an admin who has two pending invitations: both `canceled`, the one of another inviter stays. (B19, B20, B21)
11. Domains: `" @Example.COM "` stored as `example.com`; the same again changes nothing and writes no audit row; 20 and the 21st; `"https://example.com"`, `"*.example.com"`, `"localhost"`; removal of a stored value that is not valid today. (B22 to B25)
12. Two managers add different domains at once: both are stored. (B25)
13. Signed out, former member of the space, paused space: 401, 401, 403 `SPACE_PAUSED`; no row changes.
14. Organization being deleted (default space has `deletingAt`): not listed, 404 for rename and members. (B1, B13, B14)

## Traps

- `isOwnerRole` looks at whole parts of the comma list; the SQL in O uses `LIKE '%owner%'`. Use `space_owner_role_sql!` for both; no stored role differs.
- `member.role <> 'guest'` is a comparison of the whole value.
- The space and its organization share one id only for the default space. Never derive one from the other for other spaces.
- 24 lowercase letters and digits starting with a letter and containing a digit count as a generated id; 16 hex characters do not. Use `display_name`.
- `INVALID_ALLOWED_DOMAIN` is sent as the error **code**, with status 400.
- `image` is nullable and must be present as `null`.

## Open points

- TS reads the list in separate queries, so its parts can differ by a moment. A single snapshot is stricter and I chose it.
- Sealing the first memory document of an extra organization: TS relies on the client extension of the content encryption; I decided that it is sealed exactly like the personal one.
