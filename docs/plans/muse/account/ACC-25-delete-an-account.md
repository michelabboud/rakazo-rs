# ACC-25 · Delete an account: by its person and by the operator

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases), ORG-1 (audit and security events), ORG-6 (`departures::{depart, Departing, DepartureKind}`, `departure_effects::after_departure`), ORG-7 (`space_deletion::{claim_in, delete_claimed_in, DeleteFor}`), ORG-22 (`bot_teardown::destroy_bot`), MTG-8 (`disconnect_scope`), BIL-8, 9, 11 (billing), OPS-3 (program `rakazo_admin`), MSG-21 (`remove`), MSG-23 (`end_all`), ACC-13 (`revoke_all`), TOOL-40 and 41 (stored homes) |
| Grade | **C** (irreversible, sign-in, money): acceptance tests 1 to 16 exist before the run; deep review after it |
| Size | 3 sign-in routes, 1 operator command; about 1,200 new lines without tests. Two runs: first content and command (steps 1 to 3, 5, 6), then the routes (step 4) |
| Files you may create or edit | create `crates/db/src/account_deletion.rs`, `bins/api/src/account_deletion.rs`, `bins/api/src/auth_account_deletion.rs`, `bins/api/src/admin/account_delete.rs`, `bins/api/tests/pg_account_deletion.rs`, `bins/api/tests/pg_account_deletion_routes.rs`; edit `bins/api/src/auth_mounts.rs` (three routes, exemptions), `bins/api/src/auth_rate_limit.rs` (two rules), `bins/api/src/auth_routes.rs` (one field of `AuthState`; `pub(crate)` on helpers), `bins/api/src/admin/{mod,args}.rs` (one command) |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `bins/api/src/app.rs`: hand `AccountDeletion` to the sign-in routes in PostgreSQL mode |

## Scope

`POST /api/auth/request-account-deletion`, `POST /api/auth/delete-user`, `GET /api/auth/delete-user/callback`; the command `rakazo_admin account delete`; the library function both use.

Not in it: leaving a space (ORG-6), deleting a space or an organization (ORG-7, ORG-21), turning an account off (ORG-20), the screens of the apps.

## Today in Rust

- The three routes fall into `/{*rest}` and answer 404.
- `auth_routes.rs`: `require_session` (3355) gives the user with `password_hash` and the session; `request_identity_code` (3070) is the model for the mail route, `confirm_identity` (2981) for checking a password (`acquire_password_worker`, `password_work`, `verify_password`, `AuthError::invalid_password`); `fresh_oidc_auth` (1925); `create_verification`, `consume_verification` (1824, 1856); `clear_cookie_value` (2917).
- `auth_store_pg.rs:440` already stores identifiers that begin with `delete-account-` as a hash.
- A test in `auth_mounts.rs` demands a limit or a named exemption for every route that changes something.

## Tables

- `verification`: identifier `delete-account-<token>` (stored as a hash), value = user id. Proof of a provider sign-in: `oidc-reauth-<session id>`.
- `spaces`: `deletingAt`, `deletionClaimId`, `deletionAttemptId`. `leases`: key `account-deletion:<user id>`.
- Deleted by name, because no foreign key reaches them: `messaging_identities` (`userId`), the rows of C11 and C12 in spaces that stay (`memberUserId`, for suggestions `proposerUserId`), the secrets of page links, `rakazo_runs` and `rakazo_jobs` of removed chats.
- **The database does the rest** when the `"user"` row goes: cascades remove `account`, `session`, `passkey`, `member`, `space_members`, `user_devices`, `api_keys`, credentials, preferences, `push_registrations` and more; `spaces.createdByUserId` and the authors of comments and records become null. Triggers: `shred_user_vault_keys`, `shred_space_keys`, `credit_audit_account_closed`, `space_members_schedule_calendar_disconnect`. Do not write any of this again; test 8 shows that it happened.
- `security_events` and `audit_events` have no foreign key. They stay.

## Behaviour

TS: **A** = `apps/api/src/account/account-deletion.ts`, **H** = `apps/api/src/auth/session-hooks.ts`, **L** = `packages/auth/src/account-security.ts`, **I** = `packages/auth/src/index.ts`, **S** = `packages/db/src/spaces/spaces.ts`, **M** = `packages/db/src/spaces/space-members.ts`, **O** = `packages/db/src/spaces/organization-members.ts`, **K** = `apps/api/src/cli/admin/account-delete.ts`.

**Routes**

| Id | Rule | TS |
|---|---|---|
| R1 | `request-account-deletion`: no session 401. No mail delivery, or the account has a password: 400, code `EMAIL_DELETION_UNAVAILABLE`, `Email deletion is not available`. | L:63-76 |
| R2 | Token: 16 random bytes as 32 lower-case hex characters, valid 10 minutes. Several may be open at once. Answer `{"success":true}` after the mail was handed over. Limit: 3 in 600 s. | L:77-86; I:248 |
| R3 | Mail: subject `Confirm Rakazo account deletion`; `Enter this code in Rakazo to delete your account:`, the code, `This code expires in ten minutes. If you did not request deletion, ignore this email.` Text and HTML like `identity_code_email`; with the layout and language of ACC-21 when that is in main. | `packages/auth/src/email.tsx:333-353` |
| R4 | `delete-user`, body `{password?, token?, callbackURL?}`, all text. The session is read from the database, never from a cache. None: 401. `callbackURL` is accepted and has no effect. | L:89-98 |
| R5 | Account **with** a password: it must be in the body and right. Missing, empty, wrong: 400, code `INVALID_PASSWORD`, `Invalid password`. A fresh session or a provider proof does not replace it. If a token is there too, R6 applies after the password. | L:99-109 |
| R6 | Account **without** a password, `token` in the body: it is consumed, whatever happens next, and must belong to this person. Unknown, expired, used, of someone else: 404, code `INVALID_TOKEN`, `Invalid token`. A token in the address of the request counts for nothing. | L:110-111; `packages/auth/src/oidc.test.ts:1397-1408, 1722-1740` |
| R7 | Neither: `fresh_oidc_auth(session, user)` must hold. Else 403, code `REAUTHENTICATION_REQUIRED`, `Sign in again or use an email code to delete your account`. | L:112-124 |
| R8 | `GET /delete-user/callback`: always 403, and the token stays unused. | L:93-95 |
| R9 | C1 or C4 refuses: 409 with that text. Another failure: 500 as in the other sign-in routes. In both cases the account stays and the session goes on. | I:529-541 |
| R10 | Success: `{"success":true,"message":"User deleted"}` and the session cookie cleared as `sign_out` does. | open point 1 |
| R11 | The same origin rules as the other `POST` routes of the sign-in. Limit of `delete-user`: the rule of `/confirm-identity` (`CREDENTIAL_LIMIT`). | decision |

**Content** (`delete_content(user)`), in this order. "Own organizations" = organizations where the person is not a guest and everybody else is one (S:725-743).

| Id | Rule | TS |
|---|---|---|
| C1 | One attempt at a time: lease `account-deletion:<user id>`, 5 minutes, renewed while the work runs; 15 minutes in all, then `Account deletion timed out`. Held by another: 409 `Space deletion is already in progress`. | A:60, 206-225; S:81 |
| C2 | Candidates, by `createdAt`: every space of the own organizations; spaces whose only member is the person; spaces elsewhere where their role is exactly `owner`; spaces that carry the claim `account-deletion:<user id>` already. | S:755-790 |
| C3 | Claim each in its own serializable transaction with the space lock: gone → skip; another member who is not a guest, and no earlier claim of this deletion → skip; any claim younger than 5 minutes → C1's 409. Else `deletingAt` = now, `deletionClaimId` = `account-deletion:<user id>`, `deletionAttemptId` = a new UUID of this attempt. Remember the three old values. One failure gives back the claims taken so far. | S:791-875 |
| C4 | After the claims: the person owns an organization that has other members who are not guests, and none of them is an owner → 409 `Remove the other members of your organization before deleting your account`. | A:88-91; O:863-886 |
| C5 | Calendars: `disconnect_scope` for the person, then for each claimed space. All are tried, the first error ends the attempt. | A:94-97, 393-400 |
| C6 | Billing: `cancel_for_deleted_user` with the billing accounts of the own organizations. | A:100; `apps/api/src/billing/billing.ts:982-986` |
| C7 | **Teardown begins.** Leave every space outside the own organizations with ORG-6 `depart(pool, &Departing { space_id, user_id, kind: DepartureKind::AccountDeleted })`, one after the other, each followed by `departure_effects::after_departure` at once. "Not a member" and "an owner cannot leave" (nobody to hand over to): go on. | A:107-116; M:283-321 |
| C8 | Bots of the person, and all bots of claimed spaces: `destroy_bot(strict, delete_memories)`. Then computers by the same two conditions; one that another person's bot still uses stays, with the warning `account.delete.computer_in_use`. All are tried, the first error ends the attempt. | A:420-462 |
| C9 | Each claimed space: final delete of ORG-7 with "this person is the only one who is not a guest". Someone joined: the claim is given back, the space stays and counts as released from here on. Bots or computers left: C1's 409. After the commit stored files and link secrets go; a failure is logged. | A:463-480; S:877-960 |
| C10 | **Teardown done.** Pages of the person in spaces that stay: in one transaction that checks the lease end the links, delete their secrets, read the picture keys, delete the pages. Then pictures and remote secrets; a failure is logged. | A:131-157; `packages/db/src/artifacts/page-shares.ts:12-28` |
| C11 | Files of the person's private chats in spaces that stay (`artifacts.memberUserId`): first the stored files; a failure ends the attempt, so that a repeat finds them by their rows. | A:159-175 |
| C12 | Then one transaction that checks the lease: `artifacts`, `routines`, `scratchpad_items`, `member_memory_documents`, `memory_suggestions` (by `proposerUserId`), `threads`, `collections`, `taught_skills` of the person in spaces that stay. | A:176-190 |
| C13 | Bots the person deleted earlier in spaces that stay (`bot_deletions.deletedByUserId`): remove their folders and browser profiles from the old team home of the space. A failure ends the attempt; the rows let a repeat find them. | A:192-205; `packages/adapters/src/bots/child-bots.ts:1007-1029` |

**A failed attempt**

| Id | Rule | TS |
|---|---|---|
| F1 | While the work runs, every renewal of the lease also sets `deletingAt` to now for the claimed, not released spaces of this claim **and** this attempt. Another claim on one of them: the attempt has lost and stops. | A:212-221; S:523-541 |
| F2 | Error before C7: spaces this attempt claimed get their three old values back; claims an earlier attempt left keep theirs. | A:71-79; S:500-521 |
| F3 | Error from C7 on: `deletingAt` = 1970-01-01 for this claim and attempt. The spaces stay claimed and the next attempt starts at once. | A:80; S:543-555 |
| F4 | Lease lost or time over: the claims are left alone, they lapse after 5 minutes. Exception: work that notices it right after C3 or C6 hands back first, then ends. | A:83-87, 101-106, 222-225 |
| F5 | Error after C9: nothing is handed back; no space is claimed any more. | A:225 |
| F6 | Deleting again goes on from what is left, at any point. A repeat after success changes nothing. | `account-deletion.postgres.test.ts:450` |

**Ending the account**, for route and command alike

| Id | Rule | TS |
|---|---|---|
| H1 | After the content: recordings of the person's agent sessions below the data folder, when the Rust worker writes any; push registrations (`remove`); live status cards (`end_all`). The last two are logged on failure and do not stop. | H:34-42 |
| H2 | Read the organizations where the person is a full member, before the rows go. | H:43-44; O:848-857 |
| H3 | One transaction: own organizations read again; delete `messaging_identities` of the person, these organizations, the `"user"` row. (TS also names `passkey`; here the cascade does it.) | I:541; `packages/db/src/account/account-deletion.ts:5-11` |
| H4 | After the commit: security event `auth.account.deleted`; then `sync_seats` for each organization of H2. A failure is logged, the answer stays. | I:543-546; H:47-55 |

**Command** `account delete <email> [--confirm]`, with the general rules of the program (usage, `--json`, errors, account by address)

| Id | Rule | TS |
|---|---|---|
| K1 | The one account with this address, compared without case, else `No single account has that email`; then C4's check. Without `--confirm` nothing changes: `Add --confirm to permanently delete the account for <email> (<id>).`, JSON `{"userId":"…","deleted":false}`. | K:37-56 |
| K2 | No billing provider set up, but an own organization has a billing account: `Configure billing before deleting an account with billing records`. | K:63-73 |
| K3 | Event `auth.account.delete_requested` with `{"by":"operator"}` before the first change. | K:148-152 |
| K4 | Content and H1, then `revoke_all` of the person's devices (logged on failure), then H3. | K:153-176 |
| K5 | `auth.account.deleted` with `{"by":"operator"}`; one audit event `auth.account.deleted` for each organization of H2 with the actor `system`, label `operator`, target user and its id; then the seats. Output `Account deleted.`, JSON `{"userId":"…","deleted":true}`. | K:177-206, 48-50 |

## Access

The routes act on the person of the session and on nobody else; the body names no account. The command is for whoever runs programs on the server with its settings. The library runs in the system context, so **every** statement carries the user id, a claimed space id, or claim and attempt.

## Transactions and order

Lease → one transaction per claim → calendars, billing → one transaction per departure → teardown without a transaction → one final transaction per space → C10 → C12 → H3. No transaction is open during an outside call. Transactions with a lock on a space repeat on a serialization failure or a deadlock, at most three times. C9, C10 and C12 begin with `assert_lease_held`.

The request of the route may be cut off by the client. Run the work in its own task, so that a closed connection does not end it half way; the route waits for that task.

Space lock: `pg_advisory_xact_lock(hashtextextended(<space id>, 0))`, the one of ORG-4.

## Build steps

1. `crates/db/src/account_deletion.rs`: `own_organizations(conn, user)` (if ORG-6 or ORG-20 has it: use that one), `full_memberships(conn, user)`, `claim_leaving(pool, user) -> Claims { claim_id, attempt_id, spaces, taken_over }`, `restore`, `expire`, `renew(pool, &Claims, released) -> Result<bool>` (one transaction, since the hook can be dropped in the middle; `Ok(false)` only when another claim has one of the spaces, a database error is `Err`), `assert_no_owned_organization_with_members`, `delete_member_pages`, `private_files`, `delete_private_rows`, `delete_identity(tx, user)`. Check: unit tests against the database for C2 to C4.
2. Use ORG-7's `space_deletion::claim_in` (passing resume and `attempt_id`) and `space_deletion::delete_claimed_in` with `DeleteFor::Account { user_id }` (C3, C9). Do not edit `space_deletion.rs` here.
3. `bins/api/src/account_deletion.rs`: `pub struct AccountDeletion { … }` with `delete_content(user, cancel)`, `finish(user, by: DeletedBy)`, `delete(user, by)`. F1 is the renewal hook of MTG-1 (L13, L14): `with_lease(pool, key, LeaseOptions::new(ttl).on_renew(…), work)`, which runs every 60 seconds with this ttl. Write no loop of your own. The hook reads the claims from a cell that the work fills after C3 and answers `Ok(true)` while it is empty. C1's 15 minutes are a deadline of this package around the call. The stage is an enum `Preflight`, `Teardown`, `Done`; F2 to F5 is one `match` on stage and cause, with a unit test for each arm.
4. `auth_account_deletion.rs`: the three handlers. `AuthState` gets `account_deletion: Option<Arc<dyn DeletesAccount>>`; without it (memory mode) the routes answer 404 as today. Write the password check once: move the shared part of `confirm_identity` into a function, the reservation of attempts included, and use it from both.
5. `admin/account_delete.rs` and its line in the table of commands.
6. A test reads from `information_schema` every table with a column `userId`, `user_id`, `memberUserId` or `createdByUserId` that has no cascade or set-null key to `"user"` directly or through a parent, and compares it with `const NOT_REACHED: &[(&str, &str)]` (table, what deletes it or why it stays). Fill the list from the schema and put it into the report.

## Acceptance tests

`pg_account_deletion.rs` (content, with fake supervisor, calendar, billing and file store):

1. A person with an own organization (two spaces, a guest in one), an owned space elsewhere with a teammate, a membership as a member and one as a guest elsewhere. After: own spaces gone, the owned one belongs to the teammate with its bots, the bots made elsewhere belong to the owner there, all other people's rows as before. (C2, C3, C7-C9)
2. Organization with a member who is not a guest: 409 with the text, claims given back, nothing else happened. With a second owner: goes through, and the seats there are counted again. (C4, H4)
3. Calendar fails: billing not called, no bot touched, claims as before. (C5, F2)
4. Billing fails: the same. An earlier attempt had claimed one of the two spaces: that claim stays. (C6, F2)
5. A checkout opened while billing is being cancelled is refused, because the space is claimed. (C3)
6. A machine fails: error, spaces claimed with the old date; the second call finishes at once; the third changes nothing. (C8, F3, F6)
7. Private chats, collections, lessons, routines and memory of the person in a space that stays are gone, those of others are there; pages with their link secrets and pictures are gone. A file that cannot be removed ends the attempt and its row is still there. (C10-C12)
8. After success: no row of the person in any table of step 6 but the named ones; vault keys gone; calendar connection marked by the trigger; `security_events` still there. (H3)
9. Someone joins a claimed space during teardown: it stays with them and is not claimed any more; a later claim of another deletion on it does not stop this one. (C9, F1)
10. Another deletion holds one of the spaces for 1 minute: 409, earlier claims given back. For 6 minutes: taken over. (C3)
11. Two calls at once: one works, one 409. The claim's age stays below 5 minutes while the first one works longer (move `deletingAt` back, then one renewal). (C1, F1)
12. The lease row is replaced while the bots go: no space is deleted afterwards, the claims are not touched. (F4, C9)
13. Old team home cannot be saved: error, the repeat does it. (C13)

`pg_account_deletion_routes.rs` (through the served router):

14. With a password: none, empty, wrong → 400 and the account stays, also with a provider proof; right → 200, cookie cleared, old token 401, a new sign-up with the same address works. (R4, R5, R10)
15. Without: proof of this session → 200; none → 403; proof of another session → 403; mail code → 200 once; code of another person, expired, in the address → refused; `GET` callback 403 and the code still works. (R6-R8)
16. `request-account-deletion`: with a password 400; without mail 400; the row holds no readable code; the fourth within the window 429. (R1-R3)
17. Content refuses: 409 with its text and the session still works. (R9)
18. Command: unknown address; preview changes nothing; refused organization; deletion with its events and audit rows, one for each full membership, none for a guest one. (K1-K5)

19. The process stops between C9 and H3: the next call ends with the account gone. (F6)
20. A stored file that is missing already counts as removed. (C11)

Port the cases of `account-deletion.test.ts`, `account-deletion.postgres.test.ts`, `account-deletion-billing.postgres.test.ts` and `cli/admin/account-delete.postgres.test.ts` that the list does not have.

## Traps

- `member.role` is compared with exactly `guest`; "is an owner" uses ORG-2's rule for lists. C2 compares the **space** role with exactly `owner`.
- C4 comes after the claims, not before. Only a claimed default space keeps new people out.
- A released space must leave the list of F1, or the next claim on it ends this attempt.
- `expire` and `restore` name claim **and** attempt. With the claim alone they change the work of the next attempt.
- The event of H4 is written after the row is gone; it must not need a session or a membership.
- Rows that only the system context may see look missing without it. See the restricted login in `00-common.md`.

## Open points

1. Body of R10 and the code of R6: read in version 1.7.16 of the sign-in library; TS uses 1.7.30, whose source was not at hand. Compare once with a running TS server. The apps look only at whether an error came.
2. R11 is a decision: deleting an account checks a password by the same function, with the same limits, as confirming an identity.
3. H1: no Rust code writes agent session recordings today. Search `pi-sessions` first; nothing found → leave it out and say so.
4. If a needed function of another area is not in main, do not run this package. A deletion that leaves something behind cannot be repeated once the account is gone.
