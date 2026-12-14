# OPS-5 · A one-time link for the first account of a new server

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-3, MTG-1 (leases) |
| Grade | **C**: whoever has the link becomes the owner. Tests 1–14 exist before the run; deep review |
| Size | 1 route · 1 command · about 500 new lines |
| Files you may create or edit | new `bins/api/src/first_account.rs`, `bins/api/src/admin/first_account_link.rs`, `bins/api/tests/pg_first_account.rs`; edit `bins/api/src/admin/{mod,args}.rs` (one command) |
| Shared lines | `bins/api/src/lib.rs`: module line · `bins/api/src/app.rs`: mount the route, before the general `/api/auth/*` routes · `bins/api/src/auth_routes.rs`: only where `/api/auth/capabilities` is answered, one field |

## Scope

`rakazo_admin first-account-link` and `POST /api/auth/first-account`. Used by servers with closed sign-up.

## Today in Rust

Nothing; the setting `RAKAZO_FIRST_ACCOUNT_SETUP` is read once and has no effect. `/api/auth/capabilities` exists: make its field for this set-up tell the truth (L6). Creating user, password and home: as OPS-4 O4; share the function (whoever comes second moves it to `auth_home_pg.rs`).

## Tables

`deployment_settings` (row `default`, `firstAccountCreatedAt`), `verification`, `"user"`, `account`, spaces and memberships, `leases`, `security_events`.

## Behaviour

**L** = `apps/api/src/auth/first-account-link.ts`, **K** = `apps/api/src/cli/first-account-link.ts`, **F** = `apps/api/src/auth/first-account.ts`.

| Id | Rule | TS |
|---|---|---|
| L1 | The set-up is on when `RAKAZO_FIRST_ACCOUNT_SETUP` is exactly `true`. Then the start of the API fails with `RAKAZO_FIRST_ACCOUNT_SETUP requires password sign-in and closed signups on a self-hosted server` when sign-ups are open, password sign-in is off or `RAKAZO_DESKTOP_STACK_TOKEN` is set, and with `RAKAZO_FIRST_ACCOUNT_SETUP requires HTTPS or a loopback web origin` when the web origin is neither (`apps/api/src/env.ts:292-303`). Off: the route is not mounted (404) and the command says `Configure first-account setup before generating a link`, exit 1. | K:6-15; F:73 |
| L2 | Open means: switched on, `firstAccountCreatedAt` null, and no account exists other than accounts that came from a chat app (address with the messaging suffix, without regard to case). | L:39-54 |
| L3 | The command, in one transaction of at most 15 s: lock the settings row `FOR UPDATE` (create it if missing); closed → `First-account setup is closed for this deployment.`, exit 1. Write the `verification` row whose id **and** identifier are `rakazo:first-account` (insert or replace): value = SHA-256 hex of a token of 32 random bytes (base64url, 43 characters), valid 15 minutes. | L:56-91 |
| L4 | Prints `<web origin>/sign-up#setup=<token>`. An older link stops working. | L:80-91 |
| L5 | JSON `{url, expiresAt}`. | — |
| L6 | `GET /api/auth/capabilities`: with the set-up on, `firstAccountSetup` = open or not, and `registrationOpen` = false; with it off the field is absent. The answer may be kept in memory for 2 s and is set to "not open" at once after a 204 or 409 of the route. | L:13-33; `apps/api/src/auth/auth-capabilities.ts:30-57` |

| Id | `POST /api/auth/first-account` | TS |
|---|---|---|
| A1 | Header `Origin` equals the web origin, else 403 without body. | F:76 |
| A2 | Body JSON `{email, password, token}`: not JSON → 400. Token form `^[A-Za-z0-9_-]{43}$`, else 403. E-mail trimmed, lower case, at most 254, valid, else 400 `{"code":"INVALID_EMAIL"}`. Password 16 to the longest allowed, else 400. The token is judged first. | F:24-30, 78-91 |
| A3 | Not open → 409. Token unknown or expired → 403. An address of the kind that chat accounts get → 400 `{"code":"EMAIL_NOT_AVAILABLE"}`. | F:92-106 |
| A4 | Lease `rakazo:first-account`, 30 s. Held by another request, or lost on the way → 429. | F:107-122 |
| A5 | Breach check as in registration, when it is on: 400 `{"code":"PASSWORD_COMPROMISED"}`. The token is not used up. | F:107-122 |
| A6 | One transaction: lock the settings row, still open (else 409); delete the verification row with this hash that has not expired, exactly one (else 403); user (name `Account`, confirmed), password row, home; `firstAccountCreatedAt` = now; the lease is still held (else roll back, 429). | F:30-62 |
| A7 | 204. Event `auth.sign_up` `{via: "/first-account"}`. No session is made; the person signs in next. | F:123-141 |

## Access

Command: as OPS-3. Route: the token alone, plus A1. The route is under the sign-in rate limit, like the other password routes.

## Transactions and order

Hash the password and ask the breach list outside the transaction, after A3 and inside the lease. The settings row is locked first by both sides, so that a new link and a request never cross.

## Build steps

1. `first_account.rs`: `available`, `issue`, the route. 2. The command. 3. Mount. 4. Capabilities.

## Acceptance tests

1. Switched off: 404 and the text. (L1) 2. Link, then account, then sign in with the password; the person owns a home. (A6) 3. Second use of the link: 409. (L2) 4. Two requests at once with one link: one 204, the other 429 or 409; one user. (A4, A6) 5. New link: the old one gives 403. (L4) 6. After 15 min: 403. (L3) 7. Wrong origin, no origin. (A1) 8. Every case of A2, also a good e-mail with a bad token → 403. 9. An account exists already: command and route closed. (L2) 10. Breached password: 400, and the same link works with another password. (A5) 11. The lease is lost before the commit: no user, link still valid. (A6) 12. The database holds no token, only its hash. (L3) 13. The command while a request holds the row: waits, then `closed`. 14. Capabilities before and after. (L6)

## Traps

- Compare the hash in the database, not the token in the program.
- The fragment after `#` never reaches a server: the web client sends the token in the body.

## Open points

- None.
