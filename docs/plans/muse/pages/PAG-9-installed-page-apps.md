# PAG-9 · Installed page apps: install, remove, their own API, job `page.app-unused`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1, PAG-2 (`detail`, `images`, `WindowCounter`, `throttle_key`), PAG-3 (`save_state`, `image`), MEM-1 (following `pages:<user>`) |
| Grade | **C** (a bearer token of its own kind) |
| Size | 2 procedures, 6 HTTP routes, 1 job; about 1,000 new lines without tests |
| Files you may create or edit | create `crates/db/src/pages/apps.rs`, `bins/api/src/pages_pg/apps.rs`, `bins/api/src/pages_pg/app_routes.rs`, `bins/api/src/pages_pg/app_changes.rs`, `bins/worker/src/page_app_unused.rs`, `bins/api/tests/pg_page_apps.rs`; edit `crates/db/src/pages/mod.rs`, `bins/api/src/pages_pg/mod.rs` |
| Shared lines | `bins/worker/src/lib.rs`: `pub mod page_app_unused;` · the worker's handler registration: `page.app-unused` · `pg_procedures.rs`: `pageApps/install`, `pageApps/remove` |

**Before the run**, Ari or Opus writes cases 1 to 15. Deep review after the run.

## Scope

`/rpc/pageApps/{install, remove}`; under `/api/v1/page-app`: `GET` (view), `GET /images/{imageId}`, `PUT /state`, `PUT /abilities`, `DELETE`, `GET /changes`; the job.

Not in it: `POST /ask` (PAG-10), `POST /source` and `/source/follow` (PAG-11). Both use `with_app` from here.

## Today in Rust

Memory only: `rpc_pages2.rs` and `rpc_registry_fill.rs` (search `page_apps`). No `/api/v1/page-app` route. Contract types in `crates/contracts/src/artifacts.rs` (`PageAppInstall…`, `PageAbility`).

## Tables

- `page_apps`: `id, pageId, userId, spaceId, sessionId` null, `tokenHash` unique (hex SHA-256 of the whole token), `abilities` text[], `createdAt, lastUsedAt` null. The token itself is never stored.
- `pages`, `page_versions.abilities`, `page_reader_states`, `"user"`, `space_members`.
- A deleted page or user takes its apps with it (foreign keys, cascade), and a deleted space through its pages. `sessionId` and `spaceId` have **no** foreign key: see X1.
- Only the system settings see `page_apps` and `page_reader_states` (PAG-1, Tables).

## Behaviour

`P` = `apps/api/src/content/page-apps.ts`, `H` = `apps/api/src/content/page-app-routes.ts`, `B` = `packages/contracts/src/artifacts/page-abilities.ts`.

| Id | Rule | TS |
|---|---|---|
| N1 | Abilities are `ask` and `notify`, in this order everywhere. Input: at most 2, no repeats. Stored values this release does not know are left out when read. | B 7-22 |
| N2 | `install {pageId, abilities}` in one system transaction: user row `FOR NO KEY UPDATE` → page row by id, caller's space and caller as owner, `FOR NO KEY UPDATE` → none: 404 → 50 apps of this user already: 409 `CONFLICT` "You can install up to 50 page apps", code `TOO_MANY_PAGE_APPS` → insert → job. | P 31-77 |
| N3 | Approved = known ∩ asked ∩ used by the page's current version. What was asked and is not used is left out without an error. | P 53-64; B 24-33 |
| N4 | Token: `rkpa_` + base64url of 32 random bytes, 43 characters, no padding. Shown in this answer only. | P 38; packages/contracts/src/artifacts/page-apps.ts:9-11 |
| N5 | `sessionId` = the id of the session that made the call, null when there is none. Ending the session ends the app. | P 36, 62 |
| N6 | Answer `{appId, token, title, icon, iconColor}`; an unknown colour is null. `cache-control: no-store`. | P 78-85 |
| N7 | `remove {appId}`: deletes the caller's own app; always `{ok:true}`. | P 88-93 |
| J1 | Job `page.app-unused`, payload `{appId}`, replace key `page-app-unused:<id>`, one hour later, added in the transaction of N2. It deletes the app when `lastUsedAt` is still null. | P 68-74; packages/adapters/src/runs/wakeups/background-job-handlers.ts:230-234 |
| T1 | `with_app` order: address limit → token → app limit → space not paused → handler. | H 65-87 |
| T2 | Address: more than 1,200 requests a minute per address key → 429 `{"error":"Too many requests"}`, `retry-after: 60`. App: more than 600 a minute, the same answer. | H 39-42, 69-81 |
| T3 | Token: `authorization` is exactly `Bearer ` + one token of the form N4. Unknown, malformed, owner deactivated, owner no longer a member of the app's space → 401 `{"error":"Unauthorized"}`. A cookie is ignored. | P 106-128; H 74-76 |
| T4 | `lastUsedAt` is set when null or more than one hour old. | P 129-133 |
| T5 | The app acts as its owner in **the app's** space, on **its** page. No page id is ever read from the request. | P 134-139 |
| T6 | Errors: not found → 404 `{"error":"Not found"}`; a known refusal → its status with `{"error", "code"}`. All answers carry `cache-control: no-store` and `referrer-policy: no-referrer`. | H 88-106 |
| V1 | View: `{appId, page, approved}`, `page` = the answer of `pages/get` (PAG-2) for the owner. | H 119-127 |
| V2 | Picture: query `version`, a whole number above 0, else the page's current version. Answer as `pageReviews/image`. | H 129-149 |
| V3 | `PUT /state`: body at most 65,536 + 4,096 bytes, `{values}` strict. Otherwise 400 `{"error":"Invalid values"}`. Then W1 to W5 of PAG-3; its `PAGE_STATE_LIMIT` goes out with its code. | H 151-163 |
| V4 | `PUT /abilities`: body at most 4,096 bytes, `{abilities}`; else 400 `{"error":"Invalid abilities"}`. In one transaction: app, then page `FOR NO KEY UPDATE`, then N3 and the update. App or page gone: 404 "Not Found". Answer `{approved}`. | H 223-230; P 142-171 |
| V5 | `DELETE`: the app deletes itself, `{ok:true}`. | H 271-276 |
| S1 | `GET /changes`: `text/event-stream; charset=utf-8`. The page's state value is read first, then `data: changed\n\n` is sent at once. | H 278-304 |
| S2 | After each signal on `pages:<owner>` the value is read again. Only a different value sends `data: changed\n\n`. Value = `currentVersion, updatedAt, title, icon, iconColor` of the page and `updatedAt` of the owner's saved values. | H 305-310; P 178-195 |
| S3 | Every 25 s the token is checked again (T3): no longer valid → the stream ends. Valid → `: heartbeat\n\n`. | H 317-332 |
| S4 | A signal subscription that breaks ends the stream; the app connects again. A caller that goes away ends both loops. | H 311-315, 334-336 |
| X1 | The database does not end an app with its session: code does. `end_session(tx, session_id)` deletes the apps of a session that ended (sign-out, removed or revoked session). `move_session(tx, old, new)` gives them to the session that replaces it; a replaced session ends none. Password reset and "sign out everywhere" end all apps of the user: `end_all(tx, user_id)`. This package makes and tests the three functions. The calls belong where ACC-13 E1 and E2 handle the same events: name those places to the coordinator, do not edit foreign files. | packages/auth/src/index.ts:218-222, 940-973, 1120; apps/api/src/cli/admin/account-password-reset.ts:87 |

## Access

| | May |
|---|---|
| `install` | the page's owner, signed in, in the page's space |
| `remove` | the app's owner, from any of their spaces |
| `/api/v1/page-app…` | the bearer token of the app, nothing else |

An app token opens no other route: `/rpc`, `/api/artifacts` and the public API answer 401 to it.

## Transactions and order

Lock order: user → page → app. `FOR NO KEY UPDATE` is meant: a normal `FOR UPDATE` on the user row would block inserts that reference it. N2 and V4 wait for a publish that holds the page and then use its new version.

## Build steps

1. `apps.rs`: `install`, `remove`, `from_token`, `set_abilities`, `revoke`, `delete_unused`, `version_value`, `end_session`, `move_session`, `end_all`. Check: test vector for the token hash.
2. `app_routes.rs`: `pub async fn with_app(state, parts, handler)` and `pub struct AppAccess { app_id, page_id, abilities, owner, space_id }`, `still_authorized()`; `read_json(body, max)`.
3. `app_changes.rs`: one task that selects over signals, the 25 s timer and the closed channel.
4. The job handler; the procedures.

## Acceptance tests

1. Install, `restart()`, view with the token; the row holds the hash and no token. (N2-N6)
2. Asked `ask, notify`, page uses `notify`: approved `[notify]`. (N3)
3. Page of another person, page in another space of the caller, reader with a grant: 404, no row, no job.
4. 50 + 1 apps; 10 installs at once with 45 present: 50 in the end. (N2)
5. Wrong tokens: none, cookie only, `bearer` in lower case, two spaces, 42 characters, right form and unknown, token of a removed app. All 401 with the same body. (T3)
6. Owner deactivated; owner removed from the space; space paused: 401, 401, the pause answer. (T1, T3)
7. `lastUsedAt`: first use, again after 10 minutes, again after 61 minutes. (T4)
8. Limits: 601st request of an app, 1,201st of an address with wrong tokens; the database is not asked after the address limit. (T2)
9. Picture: current, old, missing version, `version=abc`, a picture of another page. (V2)
10. State: good, too large body, too many keys, wrong JSON. The owner reads the values through `pageReviews/get`. (V3)
11. Abilities: after a publish that stops using `ask`; while a publish holds the page lock. (V4)
12. Changes: first event; a save of this page; a rename; saved values; a change of another page of the owner gives nothing; a heartbeat with a short test interval; removal ends the stream within one heartbeat. (S1-S4)
13. Job: unused app removed, used app stays, repeated job harmless. (J1)
14. X1: ending one session removes only its apps; replacing a session keeps them under the new id; `end_all` leaves another user's apps. Deleting the page removes its apps without code here, and an open change stream ends.
15. The token against `/rpc/pages/list`, `/api/artifacts/x`, `/api/v1/pages/<id>/app.webmanifest`: 401.

## Traps

- The address key must be the one of PAG-2 (`throttle_key`), which groups IPv6 networks and does not trust a forwarded header blindly.
- Read the state value before the first event is sent, or a change in between is lost (S1).
- A stream must not keep a database connection between events.

## Open points

- `sessionId`: how a handler in Rust learns the id of its session. Look at the session guard's extension in `bins/api/src/auth_guard.rs`; if only the user is there, ask the coordinator for one field, since the sign-in area owns that file.
