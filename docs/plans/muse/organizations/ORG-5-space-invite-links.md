# ORG-5 · Invite links into one space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-3 (limits, mail), ORG-4 |
| Grade | **C** (one link gives access to a space). Before the run Ari or Opus writes `bins/api/tests/pg_space_invites_acceptance.rs`. Deep review after the run |
| Size | 4 procedures, 1 email; about 500 new lines without tests |
| Files you may create or edit | create `crates/db/src/space_invites.rs`, `bins/api/src/rpc_orgs_pg/space_invites.rs`; edit `bins/api/src/rpc_orgs_pg.rs` (four match arms), `bins/api/src/invitation_mail.rs` (second email), `crates/db/src/organization_members.rs` (two checks, see step 1) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod space_invites;` · `bins/api/src/pg_procedures.rs`: the four procedures |

**I** = `packages/db/src/spaces/space-invites.ts`, **M** = `packages/db/src/spaces/organization-members.ts`, **RS** = `apps/api/src/routes/spaces.ts`.

## Scope

`/rpc/spaces/invites/create`, `cancel`, `preview`, `accept` and the email with the link.

Not in it: adding someone without a link (ORG-4), invitations to the whole organization (ORG-3).

## Today in Rust

In memory only: `bins/api/src/rpc_orgs.rs` 1622 to 1813. Reuse: `invitation_limits::{allowance, record_sent, recipient_key}`, `invitation_mail::deliver` (ORG-3), `spaces::lock_space`, `space_members::require_owner`, `rpc_orgs_pg::spaces::scoped` (ORG-4).

## Tables

`space_invites`: `id` text, `spaceId`, `tokenHash` text unique, `createdByUserId`, `expiresAt`, `acceptedAt` null, `acceptedByUserId` null, `createdAt`. Only the hash of the link is stored. `member`, `space_members`, `spaces` (`deletingAt`, `pausedAt`, `isDefault`, `name`), `organization."allowedDomains"`, `"user"`, `security_events`. Deleting a space deletes its links.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| V1 | Token: 32 random bytes as base64url without padding. Stored: lowercase hex SHA-256 of the token **text**. The token appears once, in the answer, and never in a log. | I:39-41, 64, 100 |
| V2 | `create` input: `spaceId`, optional `email` (valid address, at most 254). Order of checks: M7 of ORG-4 → space owner, else 403 "Only the space owner can do that" → the owner is a guest of the organization: the same 403 → space being deleted: 404 "Space not found" → limits. | `packages/contracts/src/spaces/spaces-rpc.ts:58-60`; I:69-85 |
| V3 | At most 20 links of a space that are neither accepted nor expired; the next: 400 `BAD_REQUEST` "Too many open invite links; wait for some to be used or expire". | I:22-28, 86-89 |
| V4 | With an address and allowed domains: the address must be on one of them, or belong to a non-guest member of the organization (compare `lower()`). Otherwise 403, code `EMAIL_DOMAIN_NOT_ALLOWED`, "Only email addresses on this organization's allowed domains can be invited". Before the daily limits. | I:90-93; M:363-382 |
| V5 | With an address: the same daily limits as ORG-3 I5 to I7, counted together. The address is at its limit or the inviter may not email: the link is still created, without email. The inviter is over 50: 429 and no link. | I:94-96; M:431-461 |
| V6 | A row with `expiresAt` = now + 7 days. If it will be emailed, one `security_events` row `organization.invitation.sent` with metadata `spaceId`, `recipient` in the same transaction. | I:20, 97-109 |
| V7 | After the commit: audit `space.invite.created` (no target), then the email. Answer `{url, expiresAt}`, and `emailed` **only when an address was given**. `url` = web origin + `/invite/<token>`. | RS:279-295 |
| V8 | Email: subject "{inviter} invited you to {space} on Rakazo"; text "{inviter} invited you to join {space} on Rakazo."; button "Join {space}"; small print "This invitation expires in 7 days.". | `packages/auth/src/organization-invitation-email.tsx:34-57` |
| V9 | `cancel`: space owner. Deletes every link of the space that was not accepted; used ones stay. Audit `space.invites.cancelled`, also when there was none. `{ok:true}`. | I:120-126; RS:322-334 |
| V10 | `preview`, `accept`: token of 1 to 200 characters. The link must exist and its space not be being deleted; and it is either open (not accepted, not expired), or was used by the caller who still belongs to the space. Otherwise 404 `NOT_FOUND` "This invite link is invalid or has expired". | `spaces-rpc.ts:61-66`; I:144-180 |
| V11 | Someone who does not belong to the space, while the organization has allowed domains and they are not a non-guest member of it: their address must be on a domain, else 403 `EMAIL_DOMAIN_NOT_ALLOWED` "Your email domain is not allowed to join this organization"; and, if the server can send email, verified, else 403 `EMAIL_NOT_VERIFIED` "Verify your email address to accept this invitation". Without allowed domains the address does not matter. | I:194-200, 237-242; M:388-415 |
| V12 | `preview` answers `{spaceId, spaceName, inviterName, alreadyMember}` and changes nothing. | I:201-206 |
| V13 | `accept` by someone who belongs to the space already: `{spaceId}`, the link stays unused, no audit. | I:223; RS:313 |
| V14 | Otherwise the link is claimed with `UPDATE … WHERE "acceptedAt" IS NULL AND "expiresAt" > now`, setting `acceptedAt` and `acceptedByUserId`. Not one row, or the space is being deleted: V10. The space is paused: 403 `SPACE_PAUSED`. In both cases nothing is kept. | I:243-253 |
| V15 | No `member` row in the organization: one with role `guest`. An existing one stays as it is. | I:256-270 |
| V16 | The trigger `member_default_space_membership` adds every new member to the default space (row id `default-space-member:<memberId>`). If the link is not for the default space, that row is deleted. | I:271-277 |
| V17 | `space_members` row with role `member`; if one exists by now, its role becomes `member`. | I:279-291 |
| V18 | After the commit: audit `space.member.joined`, roster signal to the space and the caller. Answer `{spaceId}`. | RS:313-320; ORG-1 S6 |

## Access

`create`, `cancel`: owner of the named space. `preview`, `accept`: whoever is signed in and has the link; these two do **not** need membership in the named space and run in `system_tx`, finding everything through the hash. The middleware's paused check is about the actor's own space. All refusals of V10 look the same.

## Transactions and order

1. `create`: `READ COMMITTED` → `lock_space` → checks V2 to V4 → locks `invitation-sender:<user>`, `invitation-recipient:<recipient>` → insert → commit → audit → email.
2. `accept`: `SERIALIZABLE`, three attempts → find → if the organization had allowed domains: lock name `organization-members:<org>` → `lock_space` → organization `FOR SHARE` and, with domains, the caller's user and member row `FOR SHARE` → V11 again with the locked values → claim → member → space member → commit.
3. `cancel`: `lock_space` → owner → delete → commit.

## Build steps

1. `organization_members.rs`: `require_invitable(tx, org, email)` (V4) and `enforce_join_domain(conn, org, allowed, user_id, require_verified)` (V11), `lock_join_checks(tx, org, user) -> Vec<String>` if ORG-3 kept it private.
2. `space_invites.rs`: `pub fn token_hash(&str) -> String`, `create(…) -> CreatedInvite { token, expires_at, email: Option<InviteMail> }`, `cancel`, `preview`, `accept -> Accepted { space_id, joined }`. `CreatedInvite` has a hand-written `Debug` without the token.
3. `invitation_mail::space_invitation(to, space, inviter, url)`.
4. Handlers.

## Acceptance tests

1. Owner creates a link, an outsider opens it: preview, accept, guest row, one space row, no default-space row (V16), `spaces/list` of the guest shows it after `restart()`. (V1, V7, V10, V12 to V18)
2. The database contains the hash, not the token; the log of the call does not contain the token. (V1)
3. Second person with the same link: 404; the first person again: `{spaceId}`; the first after being removed: 404. (V10, V13)
4. Twenty open links: the next refused; after `cancel` possible again; used links stay. (V3, V9)
5. Link into the default space: role `member`, not the trigger's copied role. (V16, V17)
6. Allowed domains: guest from another domain, unverified, full member from another domain; domain added between preview and accept. (V4, V11)
7. Email: limits shared with ORG-3 (two organization mails and one space mail to one address use it up); `emailed` absent without an address. (V5 to V7)
8. Two accepts at once by two people: one joins. Two at once by the same person: one row, both answer the space id or one gets 404. (V14, V17)
9. Space being deleted: 404. Space paused: 403 and the link is still open afterwards. (V10, V14)
10. Create and cancel as member, guest, owner whose organization role is `guest`, outsider, signed out. (V2, V9)

## Traps

- Hash the token text as received, not the decoded bytes.
- The check for the paused space comes after the claim in the same transaction; returning the error must roll the claim back.
- `acceptedAt` and `expiresAt` use one `now` taken inside the transaction.
- Reading `allowedDomains` before the lock is not enough; V11 uses the values read under the lock.
- `joined:false` sends no audit, but ORG-1's roster signal still goes out (it follows every success).

## Open points

None.
