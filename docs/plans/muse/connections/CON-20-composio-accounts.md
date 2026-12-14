# CON-20 · Composio, part 1: client, app directory, accounts, sign-in, removal

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-10 |
| Grade | C — provider key, sign-in, ends access |
| Size | about 1,400 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/composio/{mod,client,sessions,directory,accounts,errors}.rs`, `crates/adapters/src/apps/composio/testdata/*.json`, `crates/adapters/tests/composio_accounts.rs` |
| Shared lines | `crates/adapters/src/apps/mod.rs`: `pub mod composio;`, factory entry `composio` in the settings |

## Scope

A connector with the parts catalog, connected lists, readiness, begin, complete, revoke, resolve, cancel and identity. Tools and their execution are CON-21; calendars CON-25.

## Today in Rust

`crates/adapters/src/connectors.rs:478` `ComposioSettings` reads the environment. There is no client. The TS code uses a vendor package; this package speaks the HTTP interface directly with `reqwest`.

## HTTP interface

Base `https://backend.composio.dev`, header `x-api-key`. Time limit 60 s; answers at most 10 MB. Two retries (waiting 0.5 s, then 1 s, or `retry-after` up to 60 s) for connection errors, 408, 409, 429 and 5xx — **never for execute, proxy, link and create session**. No redirects. A list in a query is one value joined by commas. All paths below `/api/v3.1/`:

| Call | Request | Used answer |
|---|---|---|
| `POST tool_router/session` | `{user_id, manage_connections:{enable:false}, workbench:{enable:false}, toolkits?:{enable:[…]}, connected_accounts?:{toolkit:[ids]}, multi_account?:{enable:true, max_accounts_per_toolkit:10, require_explicit_selection:true}}` | `session_id` |
| `GET tool_router/session/{id}` | | exists or 404 |
| `GET tool_router/session/{id}/toolkits` | `cursor, limit, is_connected, search` | `items[].{slug,name,meta.logo,is_no_auth,connected_account{id,status}}`, `next_cursor` |
| `POST tool_router/session/{id}/link` | `{toolkit, callback_url}` | `connected_account_id, redirect_url` |
| `GET connected_accounts` | `user_ids, toolkit_slugs, statuses, cursor` | `items[].{id,status,toolkit.slug}`, `next_cursor` |
| `GET` / `DELETE connected_accounts/{id}` | | `id, status` |
| `GET toolkits` | `limit, cursor` | `items[].{slug,no_auth,composio_managed_auth_schemes,meta.description}`, `next_cursor` |
| `GET auth_configs` | `limit, cursor` | `items[].{status,toolkit.slug}`, `next_cursor` |
| `POST tools/execute/proxy` | `{endpoint, method, connected_account_id, parameters?, body?}` | `status, data` |

**Before writing the client compare this table with the vendor's published interface description and write a sample answer of every call into `testdata/`.** See Open points. Unknown fields are ignored; a missing needed field is an error that names the field.

## Behaviour

`C` = packages/adapters/src/providers/integration/composio/composio-connector.ts, `E` = composio-errors.ts, `D` = composio-catalog-cache.ts, all in that folder. `key(slug)` = trimmed, lower case.

### Errors

| Id | Rule | TS |
|---|---|---|
| E1 | `is_outage`: no answer (time-out, connection, cancelled), 408, 429, 5xx. | E:6-11 |
| E2 | `is_stale_account`: 400 with slug `ToolRouterV2_InvalidConnectedAccountIds`; the ids are the words `ca_…` of its message. | E:14-27 |
| E3 | Text contains `ToolkitsIsNoAuth` or `does not require authentication` → no sign-in needed; `ToolRouterV2_NoManagedAuth` → no sign-in possible; 404 → gone. | E:57-68 |
| E4 | Every message that leaves this module is cleaned with the same rules: named credential fields in texts and objects, `COMPOSIO_API_KEY …`, `ak_…`, `ck_…`, `sk-or-v1-…`, `Bearer …`. In objects the value of a credential field becomes `[redacted]`; two keys that become equal get `~2`, `~3`. | E:152-212 |

### Owner and sessions

| Id | Rule | TS |
|---|---|---|
| S1 | User id at the provider: `organization:<id>` for shared, else the person's id. Not the Space: an old decision, keep it. | composio-account-tools.ts:39-41 |
| S2 | One directory session per owner, kept in memory, checked with GET before use, created anew if that fails. | C:311-327 |
| S3 | Key of an execute session and creating it with accounts belong to CON-21; put the create call here with all its fields. | C:157-173, 433-447 |

### Directory

| Id | Rule | TS |
|---|---|---|
| D1 | Loaded with the session of the owner `__rakazo_catalog__`: all app pages of 50, at the same time the details (`toolkits` by 1,000 and `auth_configs` by 100). Details fail → apps without details; only `auth_configs` fail → nobody is hidden. At most 200 pages. | C:487-553; integrations/connector-catalog.ts:14-27 |
| D2 | Entry: `slug, name, logo or null, noAuth, description?`. Name of `whatsapp` is `WhatsApp Business`. | C:151-155, 497-507 |
| D3 | `needs_setup`: sign-in needed, the list of managed ways is present and empty, and no `ENABLED` own configuration. Such an app is hidden unless the owner has an account of it, active or not. | C:529-552; D:17-31 |
| D4 | Kept 1 h. Older → the old list is returned at once and one refresh runs; it fails → the old list stays. First load: callers share it, its error goes to them. One cache per key. | D:15-72 |
| D5 | Catalog = directory + connected marks, filtered by the search text (integrations/connector-catalog.ts:3-12), `connectorId: "composio"`. Connected = active account or no sign-in needed. | C:144-148, 452-463 |
| D6 | `canonical(slugs)`: the spelling of the directory, else upper case; unique by `key`, sorted. Directory missing → upper case. | C:469-481 |

### Accounts

| Id | Rule | TS |
|---|---|---|
| A1 | `account_ids(owner, apps, statuses)`: all pages, at most 20. | C:176, 898-918 |
| A2 | Active refs: `ACTIVE`. Refs to reconnect: `EXPIRED, INACTIVE, FAILED, REVOKED`. | C:131, 568-576 |
| A3 | Ids of one app: list; nothing or an error → the session's connected apps, active account of that app. Caller gone → its error, not an empty list. | C:870-896 |
| A4 | `connection_ready`: session apps searched by slug (50); same `key` and active, or no sign-in needed. | C:799-805 |
| A5 | `wait(id, 20 s)`: ask every 1 s, growing by half up to 5 s; `ACTIVE` → ready; `FAILED`, `EXPIRED`, `REVOKED` → failed; time over → failed. | vendor package, see Open points |

### Sign-in and removal

| Id | Rule | TS |
|---|---|---|
| B1 | Begin: `link` in the owner's session. With an address: state = account id; without id → `Authorization has no connection request ID.` | C:756-779 |
| B2 | Without an address: wait 20 s; state = account id, else request id, else the app; completion needed for `gmail`, and for an organization when there is an id. | C:765-774 |
| B3 | No sign-in needed → `{none, state: app}`. No sign-in possible → `AuthUnavailable`. Others → cleaned error. | C:780-788 |
| B4 | Complete does nothing and returns the state. | C:807-812 |
| B5 | Resolve: a ref other than the slug → `wait(ref)`; ready and not excluded → id, else nothing — never another account. Slug: ids of the app minus the excluded; exactly one → it. | C:945-972 |
| B6 | Revoke: ids of the app named by the ref (A3), first one; none → `wait(ref)`; else the ref itself; then DELETE. 404 counts as done. An error before the DELETE is `PreDelete`. | C:814-850 |
| B7 | Cancel: DELETE by id, 404 counts as done, empty id does nothing. | C:926-938 |
| B8 | Traits: resolves accounts, identifies accounts, cancels authorizations. It does **not** list before sign-in and does **not** remove unreferenced accounts. | C:275-980 |
| I1 | Identity only for `gmail`: active refs once, then per ref the profile through the proxy (`GET https://gmail.googleapis.com/gmail/v1/users/me/profile`); `emailAddress` trimmed, lower case. 401, 403, 404, stale or unknown account → none. Other status → error `Mailbox profile lookup returned HTTP <status>`. | composio-account-identity.ts:6-44; integrations/account-identity.ts:1-8 |

## Access

The key is in the header only. The caller decides whose accounts are asked; this module never takes a user id from a request body.

## Transactions and order

None here. Callers may hold a provider lock: therefore every call takes the cancel signal and the deadline of its context.

## Build steps

1. Client and samples, test server on the loopback address given by a test-only base address. 2. Errors. 3. Directory. 4. Accounts. 5. Sign-in. 6. Put it into the settings factory.

## Acceptance tests

Must exist before the run: 3–6, 8.

1. Directory: 3 pages; details fail; `auth_configs` fail; app without setup hidden, shown with an expired account. (D1–D3)
2. 20 readers at the first load → one load; after 1 h the old list at once, one refresh; refresh fails. (D4)
3. Begin: address, no address, no sign-in needed, no sign-in possible, 500. (B1–B3)
4. Resolve: two new accounts → none; one excluded; a ref that fails never returns another account. (B5)
5. Revoke: 404, 500 in the list (`PreDelete`), 500 in the DELETE, time-out in the DELETE. (B6)
6. No retry of link, execute, proxy: counted at the server. (interface)
7. 21 pages of accounts → error, not an endless loop. (A1)
8. Key and tokens in error texts and objects are removed. (E4)
9. Cancelled caller in A3. (A3)

## Traps

- `slug` spelling differs between calls (`GMAIL`, `gmail`). Compare by `key`, send the directory's spelling.
- `waitForConnection` in TS swallows errors in B2 and B5; only there.
- A 60 s limit per call is longer than what the caller may have left. The caller's deadline wins.

## Open points

- The table of calls was read from the vendor package's core 0.30.0 and client 2.1.33; the TS repository pins 0.28.0 and 2.0.1. If the published interface differs, stop and report before building.
