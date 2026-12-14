# ORG-3 · Organization invitations

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-2 |
| Grade | **C** (membership, email proof). Before the run Ari or Opus writes `bins/api/tests/pg_organization_invitations_acceptance.rs`. Deep review after the run |
| Size | 4 procedures, 1 email; about 800 new lines without tests |
| Files you may create or edit | create `crates/db/src/organization_invitations.rs`, `crates/db/src/invitation_limits.rs`, `crates/db/src/own_space.rs`, `bins/api/src/rpc_orgs_pg/invitations.rs`, `bins/api/src/invitation_mail.rs`; edit `bins/api/src/rpc_orgs_pg.rs` (four match arms, two fields) and `crates/db/src/organization_members.rs` (error variants) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod organization_invitations;` `pub mod invitation_limits;` `pub mod own_space;` · `bins/api/src/lib.rs`: `mod invitation_mail;` · `bins/api/src/app.rs`: the mail queue and the recipient key as fields of `OrgsPg` · `bins/api/src/pg_procedures.rs`: the four procedures |

**M** = `packages/db/src/spaces/organization-members.ts`, **R** = `apps/api/src/routes/organizations.ts`.

## Scope

`/rpc/organizations/invitations/create`, `cancel`, `preview`, `accept`, the invitation email, and the daily email limits that space invites (ORG-5) share.

Not in it: the list of pending invitations (ORG-2, B17), space invite links (ORG-5), seat counting at the payment provider (billing area; call the hook named in step 5 if it exists).

## Today in Rust

In memory only: `bins/api/src/rpc_orgs.rs` 1192 to 1383. There is no invitation email anywhere. Reuse: `bins/api/src/auth_mail.rs` (`AuthMailQueue`), the English mail builders near `bins/api/src/auth_routes.rs:2845-2875` as the model for text and HTML, `rakazo_db::system_tx`, `change_signals`, `security_events` (ORG-1), `audit_events` (TOOL-1), `organization_members::{lock, require_manager}` and the domain check (ORG-2).

## Tables

`invitation`: `id` text (UUID), `organizationId`, `email` (lowercase), `role` text null, `status` `pending` | `accepted` | `canceled`, `expiresAt`, `createdAt`, `inviterId`. No unique key on the address: the members lock keeps one pending row per address. `member`, `space_members`, `spaces`, `organization."allowedDomains"`, `"user"` (`email`, `emailVerified`, `name`, `locale`), `leases` (read `account-deletion:<userId>`), `security_events` (type `organization.invitation.sent`, metadata `{organizationId, recipient}`). Nothing sealed. Deleting an organization deletes its invitations.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| I1 | `create` input: `organizationId`, `email` (a valid address, at most 254 characters). Stored trimmed and lowercased. | `packages/contracts/src/spaces/spaces-rpc.ts:110-112`; M:182-184, 501 |
| I2 | Only a manager (words of ORG-2): member 403 "Only the organization's owner and admins can do that", non-member 404 "Resource not found". | M:506 |
| I3 | The address belongs to a non-guest member, compared case-insensitively: 409 `CONFLICT`-class answer with code `ALREADY_MEMBER`, message "They are already a member". A guest can be invited. | M:507-515, error class M:34-142 |
| I4 | Allowed domains are set and the address is on none of them: 403, code `EMAIL_DOMAIN_NOT_ALLOWED`, "Only email addresses on this organization's allowed domains can be invited". Checked before the limits. | M:516-522 |
| I5 | Email goes out only if the server can send email **and** the inviter's own address is verified (*may email*). | M:456 |
| I6 | An address gets at most 3 invitation emails in 24 hours, counted over all organizations and spaces. Past that nothing is sent. | M:443-457; constants M:17-31 |
| I7 | An inviter sends at most 50 invitation emails in 24 hours. The next one that would be sent: 429 `TOO_MANY_REQUESTS` "Too many invitations today; try again tomorrow", and nothing is stored. | M:458-459 |
| I8 | May email, but the address is at its limit, and a pending unexpired invitation exists: that one comes back unchanged, nothing is written, no audit row, no signal. | M:545-548; R:220-229 |
| I9 | At most 50 pending unexpired invitations for one organization. With 50 and none for this address: 400 `BAD_REQUEST` "Too many pending invitations; cancel some or wait for them to expire". Inviting an address again does not count against it. | M:540-549 |
| I10 | Otherwise: all `pending` rows of this address become `canceled`, one new row with role `member`, `expiresAt` = now + 7 days. The old link stops working. | M:550-567 |
| I11 | If it will be emailed, one `security_events` row (type `organization.invitation.sent`, user = inviter, metadata `organizationId`, `recipient`) is written **in the same transaction**. These rows are what I6 and I7 count, so canceling or resending resets nothing. | M:464-471, 568-572 |
| I12 | `recipient` = hex HMAC-SHA256 of the lowercase address with the key K, where K = hex HMAC-SHA256 of the text `organization-invitation-recipient` with the server's auth secret. The key of the outer HMAC is the **hex text** of K. | `apps/api/src/email/invitation-email.ts:6-10`; `apps/api/src/router.ts:309-311` |
| I13 | After the commit: audit `organization.invitation.created` (target `invitation`/id) and the organization signal, then the email. Answer `{url, emailed}`; `url` = web origin + `/join/<id>`. `emailed` is true only if the provider accepted the message; a failure is logged and gives `false`, never an error. | R:213-236; `invitation-email.ts:13-35` |
| I14 | Email: subject "{inviter} invited you to {organization} on Rakazo"; text "{inviter} invited you to join {organization} on Rakazo."; button "Join {organization}" with the link; small print "This invitation expires in 7 days. Sign in with this email address to accept it." | `packages/auth/src/organization-invitation-email.tsx:6-28` |
| I15 | `cancel`: manager only (I2). A pending row with this id **and** this organization becomes `canceled`, with audit `organization.invitation.cancelled` (two l) and the signal. Nothing matched: no audit, no signal. Always `{ok:true}`. | M:578-591; R:239-256 |
| I16 | `preview` and `accept` look the row up by id: pending, not expired, live organization. Otherwise 404 `NOT_FOUND` "This invitation is invalid or has expired". | M:618-634 |
| I17 | The caller's address, trimmed and lowercased, must equal the invited one: otherwise 403, code `INVITATION_EMAIL_MISMATCH`, "Sign in with the email address this invitation was sent to". | M:635-640 |
| I18 | If the server can send email and the caller's address is not verified: 403, code `EMAIL_NOT_VERIFIED`, "Verify your email address to accept this invitation". Without email delivery this check is off. | M:641-642; R:265, 274 |
| I19 | The address is no longer on an allowed domain: 403, code `EMAIL_DOMAIN_NOT_ALLOWED`, "Your email domain is not allowed to join this organization". | M:643-644 |
| I20 | `preview` answers `{organizationName, inviterName}` and changes nothing. | M:648-654 |
| I21 | `accept`: an account that is being deleted (`leases` row `account-deletion:<userId>` with `expiresAt` in the future) gets 409 `CONFLICT` "Your account is being deleted". | M:684-691 |
| I22 | The invitation is claimed with one `UPDATE … WHERE status = 'pending' AND "expiresAt" > now`; not exactly one row: I16. | M:692-696 |
| I23 | The new role is the shown role of `invitation.role` (null → `member`). Already a non-guest member: I3's answer, and the invitation stays pending (the transaction rolls back). A guest becomes a full member and keeps their spaces. | M:697-705 |
| I24 | A new member gets a `member` row and **none** of the existing spaces. The trigger `member_default_space_membership` adds them to the default space with the row id `default-space-member:<memberId>`: delete that row in the same transaction. | M:706-722 |
| I25 | They land in a new space of their own named "Personal" (they are its owner, not the default space), with the first memory document `# Space memory\n\n` and notification preferences. Someone who already belongs to 32 spaces of this organization gets none and lands in the first of them (`createdAt`, `id`). | M:723-736; `packages/db/src/spaces/spaces.ts:23, 97-158` |
| I26 | After the commit: audit `organization.member.joined` (target `invitation`/id), the seat count at the payment provider as best effort, the organization signal, and the roster signal to the caller. Answer `{spaceId}`. | R:269-287 |

## Access

`create` and `cancel`: managers of the organization in the input. `preview` and `accept`: any signed-in person, decided only by I16 to I19. The caller is not a member yet, so these reads run in `system_tx` and name the invitation id. The answer to an unknown id and to one of a deleted organization is the same.

## Transactions and order

1. `create`: `READ COMMITTED`, up to three attempts → lock name `organization-members:<org>` → manager → I3 → I4 → lock name `invitation-sender:<userId>` → lock name `invitation-recipient:<recipient>` → counts → I8/I9 → writes → commit → audit → signal → email.
2. `accept`: `SERIALIZABLE`, three attempts → find and check (I16 to I19) → lock name `organization-members:<org>` → lock name `organization-spaces:<org>` → `SELECT "allowedDomains" FROM organization … FOR SHARE`, and, only if it is not empty, the caller's `"user"` row and `member` row `FOR SHARE` (M:340-357) → default space `FOR SHARE` with `deletingAt` null, else I16 → I21 with `FOR SHARE` → claim → member → own space → commit. The reads before the locks are valid because a change by someone else makes a serializable transaction fail and run again.
3. No email and no provider call inside a transaction.

## Build steps

1. `invitation_limits.rs`: `pub struct Allowance { pub may_email: bool, pub send: bool }`, `pub async fn allowance(tx, inviter_id, recipient, server_sends) -> Result<Allowance, InviteLimitError>`, `pub async fn record_sent(tx, inviter_id, metadata)`, `pub fn recipient_key(auth_secret: &[u8], email: &str) -> String`. Unit test with a fixed secret against a value computed with `openssl dgst -sha256 -hmac` twice, written into the test as a constant.
2. `own_space.rs`: `pub async fn insert(tx, OwnSpace { organization_id, user_id, name, now }, seal) -> Result<String, sqlx::Error>`: space (`isDefault` false, `createdByUserId` = the user), space member `owner`, memory document, preferences. ORG-4 checks the existing `store_pg.rs` `create_space` (3461) against it.
3. `organization_invitations.rs`: `create`, `cancel`, `preview`, `accept`, with `pub struct CreatedInvitation { id, email, organization_name, inviter_name, created, send }`.
4. `invitation_mail.rs`: `pub(crate) fn organization_invitation(to, organization, inviter, url) -> TransactionalEmail` with text and HTML, every inserted value escaped in HTML and line breaks removed from the subject; `pub(crate) async fn deliver(queue, mail) -> bool` using a permit of `AuthMailQueue` (make `reserve`/`deliver` reachable for the crate).
5. Handlers in `rpc_orgs_pg/invitations.rs`. Seat counting: if the billing area already has a function that syncs seats, call it after the commit and log a failure; if not, leave one `TODO(billing)` line and report it.

## Acceptance tests

1. Owner invites, the second account accepts: one `member`, one own space "Personal", no row in the default space, `invitation.status = accepted`, answer names the new space; after `restart()` the person sees only their space. (I10, I23 to I26)
2. After the accept there is no row `default-space-member:<memberId>`; the trigger wrote one in the same transaction. (I24)
3. Second invitation to the same address: new id, the old one `canceled`, the old link 404. (I10, I16)
4. 50 pending: the 51st address refused, an address among the 50 accepted. Expired rows do not count. (I9)
5. Three emails to one address from two organizations: the fourth call gives the pending link with `emailed:false` and writes nothing; without a pending one it creates one unsent. (I6, I8)
6. 50 emails by one inviter: the next is 429 and stores nothing; canceling all does not reset it; a row 25 hours old does not count. (I7, I11)
7. Inviter with an unverified address: invitation stored, no email, `emailed:false`, no `security_events` row. (I5)
8. Mail provider fails: `emailed:false`, the invitation is stored. (I13)
9. Wrong account, unverified account with and without a mail provider, domain removed meanwhile: exact code and message; the invitation stays pending. (I17 to I19)
10. A guest accepts: role changes, their spaces stay, a new own space comes. With 32 spaces: no new one. (I23, I25)
11. Two accepts of the same invitation at once: one succeeds, the other gives I16 or I3, one member row. (I22)
12. Accept while another transaction sets `deletingAt` on the default space: it waits, then 404. Accept with a running account deletion: I21. (I21)
13. Member, guest, outsider, signed out on `create` and `cancel`; `cancel` with an id of another organization answers `{ok:true}` and changes nothing. (I2, I15)
14. Mail: subject, text, link; a name with `<b>` is escaped in HTML. (I14)

## Traps

- "cancelled" in the audit action, `canceled` in the column.
- Case-insensitive comparison is equality of `lower()`, never `ILIKE` (an underscore in an address would be a wildcard).
- The 24 hours and the 7 days are computed from one `now` of the transaction, not from several clock reads.
- I8 needs *may email* to be true: an inviter who may not email always gets a fresh invitation.
- The link contains the invitation id; do not log it.

## Open points

- TS sends this email in the language of the invited account, else the inviter's. Rust has English mail only today. Built in English, as the other Rust mails; the translated catalogues are a separate piece of work for all mails.
