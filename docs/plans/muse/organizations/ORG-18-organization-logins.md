# ORG-18 · Logins an organization shares with its bots

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-2 (mount, manager check), MOD-3 (local sealing), MTG-1 (`with_lease`), ORG-1 and ACC-1 (events) |
| Grade | **C** (a password passes through, a signed-in session is stored, admin rights). Before the run Ari or Opus writes `bins/api/tests/pg_organization_logins_acceptance.rs`. Deep review after the run |
| Size | 7 procedures; about 800 new lines without tests |
| Files you may create or edit | create `crates/db/src/organization_logins.rs`, `crates/adapters/src/protected_browser.rs` (types and trait only), `bins/api/src/rpc_orgs_pg/logins.rs`; edit `bins/api/src/rpc_orgs_pg.rs` (seven match arms, one field `login_browser`) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod organization_logins;` · `crates/adapters/src/lib.rs`: `pub mod protected_browser;` · `bins/api/src/pg_procedures.rs`: the seven procedures |

**R** = `apps/api/src/routes/organization-vault.ts`, **K** = `packages/contracts/src/integrations/organization-vault.ts`, **X** = `packages/contracts/src/integrations/organization-vault-problems.ts`.

## Scope

`/rpc/organizations/vault/settings`, `signIn`, `revokeSession`, `list`, `create`, `setAgents`, `remove`.

Not in it: the browser in a container that signs in (ORG-28; until it is there `signInAvailable` is false and `signIn` refuses); the vault of a person (ORG-16). In TS nothing reads a stored session yet: no run uses it. Do not add a use.

## Today in Rust

Memory only: `bins/api/src/rpc_orgs.rs` 1853 to 2085. The input checks of `vault_sign_in` and the types in `rakazo_contracts` are right and can be reused.

## Tables

- `organization_logins`: `id`, `organizationId`, `name`, `origin`, `sessionCipher` null, `sessionVersion` integer default 0. No times, no unique name.
- `organization_login_grants`: primary key (`loginId`,`botId`). They go with the login and with the bot by foreign key.
- Sealed: `sessionCipher`, with `rakazo_auth::secret_seal`, associated data = the login's `id`. Always the local format, also when a remote store is configured (R:211-219; `apps/api/src/spaces/organization-login-browser.ts:3-6`).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| L1 | All seven need a manager of the organization of the caller's active space (the words of ORG-2); else the 403 of `require_manager`. Reads check it in their transaction; writes take the organization lock of ORG-2 (`organization_members::lock`) first. | R:62-76 |
| L2 | A login in answers: `id`, `origin`, `name`, `botIds` (only bots that are not archived, ordered by id), `hasSession`. Never the session, its version or a page content. | R:78-94; K:34-41 |
| L3 | `list`: ordered by `name`, then `id`. `settings`: `{signInAvailable, logins, agents}`; `agents` = `{id, name}` of every bot that is not archived in **every** space of the organization, ordered by `name`, `id`. | R:122-136, 282 |
| L4 | `create` `{name, origin, botIds}`: name trimmed, 1 to 100. `origin` at most 2,048, HTTPS, no port in the URL (an explicit 443 is none), no user name, password or `*` in the host; stored as origin. Messages: "Protected sign-in requires an HTTPS site on port 443", "Enter an HTTPS site without credentials". At most 100 ids. | K:6-33, 61-63 |
| L5 | Bots: each once; every id must be a bot of this organization that is not archived, read `FOR SHARE` in id order. Else 400 "Choose active agents in this organization". | R:37-58 |
| L6 | `setAgents` `{loginId, botIds, expectedBotIds?}`: lock the login row. With `expectedBotIds`, it must be the same set as the `botIds` of L2 now, else 409 "Agent access changed. Reopen Manage access and try again.". Then L5, except that an id that already has a grant is no error; if it is archived or gone it is dropped. The grants become exactly the active ids. | R:298-333 |
| L7 | `remove`: `{ok: true}`. `revokeSession`: `sessionCipher` null, `sessionVersion` + 1, also when there was none; answers the login. | R:272-281, 334-342 |
| L8 | An unknown id, or one of another organization: 404 "Organization login not found". | R:25-29 |
| L9 | After each committed write: the organization signal to the members (`change_signals::organization`), never failing the call. | R:102-119 |
| S1 | `signIn` input: `loginId`, `url` (trimmed, rules of L4), `usernameLabel`, `passwordLabel`, `submitLabel`, `successHeading` (trimmed, 1 to 300), `username`, `password` (1 to 4,096, not trimmed). No other fields. | K:46-59 |
| S2 | Order: L1 → the login exists (L8) → a browser is available, else 400 "Protected sign-in is unavailable" → the URL's origin is the login's and it has no user name or password, else 400 "Enter a sign-in page on the saved site". | R:139-160 |
| S3 | Everything after that within 100 seconds, under the lease `organization-login-sign-in:<organizationId>` (120 s). The lease is taken: 429 `TOO_MANY_REQUESTS` "A protected sign-in is already in progress for this organization". Lease lost or time over: 503 "Protected sign-in timed out". | R:161-170, 254-269 |
| S4 | Steps for the browser, in this order: fill text box `usernameLabel`, fill text box `passwordLabel`, click button `submitLabel`, wait for heading `successHeading`. | R:174-197 |
| S5 | Browser errors: `SignInRejected` → 400 "The protected sign-in could not finish"; `Capacity` → 503 "Protected sign-in is busy. Try again shortly."; `Timeout` → 503 "Protected sign-in timed out"; `Configuration` → 503 "Protected sign-in is unavailable"; every other → 500 without details. One warning with organization id, login id and the code. Any other error value is replaced, never wrapped: it could hold form values. | R:199-232 |
| S6 | Kept of the browser's state: cookies whose domain is the URL's host, or starts with a dot and is a parent of it; storage of the URL's origin only. Nothing left (no cookie, no stored value): 400 "The site returned no session data". | R:233-250 |
| S7 | The state is stored as JSON `{cookies, origins}` in the browser's field names, sealed. Saving in a new transaction: L1 again, same organization (else L8), not yet timed out, `assert_lease_held`, then update `WHERE id, organizationId, sessionVersion = <read at the start>` with version + 1. No row: 409 "The session changed while you were signing in". Then L9 and the login. | R:211-253 |
| S8 | The caller hangs up: the browser is stopped, nothing is saved. | R:200, 266 |

## Access

L1 and nothing wider. A manager may name bots of spaces they are not in; they see only id and name. Guests, members and managers of another organization get the same 403 whether or not the login exists. ACC-1's middleware writes, from the table of ORG-1 A12, the events `credential.changed` and `credential.deleted` (kind `organization_login_session`, field `loginId`; `apps/api/src/auth/security-audit.ts:19-136`).

## Transactions and order

Writes: organization lock → manager → login row `FOR UPDATE` → bots `FOR SHARE` → write → commit → signal. `signIn` has no open transaction while the browser runs.

## Build steps

1. `protected_browser.rs`: `ProtectedBrowserRequest { url, steps }`, `BrowserState { cookies, origins }` (serde names as in `packages/adapters/src/browser/protected-browser.ts:1-15`, `expires` as number), `ProtectedBrowserError` (six codes), `trait ProtectedBrowser { fn sign_in(&self, request, cancel) -> BoxFuture<Result<BrowserState, ProtectedBrowserError>> }`. `Debug` of request and state prints no value.
2. `organization_logins.rs`: L2 to L8 and `begin_sign_in`, `save_session`.
3. `logins.rs`; `OrgsPg.login_browser: Option<Arc<dyn ProtectedBrowser>>`, `None` in `app.rs` until ORG-28.

## Acceptance tests

With a fake `ProtectedBrowser` that records requests and can fail, wait or return a given state.

1. Create with two bots, list, `restart()`, list; another organization's manager sees nothing; a bot of another organization refused and nothing saved. (L1 to L5, L8)
2. `setAgents`: expected set right, wrong and absent; an archived bot that had a grant is dropped without an error; a new archived one is an error. (L6)
3. Every procedure as owner, admin, member, guest, outsider, signed out. (L1)
4. Origins: port 8443, `:443`, `http`, user name in the URL, `*.example.com`. (L4)
5. `signIn` without a browser: 400 after the 404 check and before the URL check. (S2)
6. A good sign-in: four steps in order, `hasSession` true, version 1, the column opens with the login's id and holds only the cookies and storage of S6. (S4, S6, S7)
7. Cookies for `.example.com`, `example.com`, `.other.com`, `login.example.com` on `login.example.com`. (S6)
8. Each browser error; two sign-ins at once; revoked during the sign-in: 409 and no session; manager made a member during it: 403 and no session. (S3, S5, S7)
9. The user name, password and cookie values are in no answer, log line, event or error. (S5)
10. Remove: login and grants are gone; removing a bot ends its grant. (L7)

## Traps

- `hasSession` is the only thing anyone learns about the stored session.
- `sessionVersion` is raised by `revokeSession` too: that is what makes S7 refuse.
- Do not use the lease's end as a reason to retry the sign-in: it has outside effects.

## Open points

None.
