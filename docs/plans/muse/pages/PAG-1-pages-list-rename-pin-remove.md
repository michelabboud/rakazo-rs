# PAG-1 · Pages: list, rename, pin, remove, and the mount of the whole area

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area (T6), allow list (T3), MEM-1 (`crates/db/src/space_changes.rs`) |
| Grade | **A** |
| Size | 4 procedures and the PostgreSQL mount for 24 names; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/pages/mod.rs`, `crates/db/src/pages/access.rs`, `crates/db/src/pages/library.rs`, `crates/db/src/pages/signals.rs`, `bins/api/src/pages_pg/mod.rs`, `bins/api/src/pages_pg/library.rs`, `bins/api/tests/pg_pages_acceptance.rs`; edit `bins/api/src/rpc_pages2.rs` (only: `pub(crate)` on the pure functions named below), `bins/api/src/rpc_registry_fill.rs` (only: the four `pageReviews/*` and `pageApps/*` routes become a separate function) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod pages;` · `bins/api/src/lib.rs`: `mod pages_pg;` · `bins/api/src/app.rs`: the pages mount of Build step 5 · `bins/api/src/pg_procedures.rs`: `pages/list`, `pages/rename`, `pages/pin`, `pages/remove` |

## Scope

`/rpc/pages/list`, `/rpc/pages/rename`, `/rpc/pages/pin`, `/rpc/pages/remove` on PostgreSQL. The module layout, the access helpers, the change signals and the mount that PAG-2, PAG-3 and PAG-8 to PAG-11 extend.

Not in it: `pages/get`, `pages/setVisibility`, shared links (PAG-2); `pages/ask` (PAG-10); `pages/readSource`, `pages/followSource` (PAG-11); `pageReviews/*` (PAG-3, PAG-8); `pageApps/*` (PAG-9); `pins/*` (MEM-1).

## Today in Rust

- All 24 names answer from memory. `bins/api/src/rpc_pages2.rs` (`router` 2446) has 20 of them; `bins/api/src/rpc_registry_fill.rs:338-341` has `pageApps/remove`, `pageReviews/list`, `pageReviews/comments`, `pageReviews/draft`. Both are mounted in both modes.
- Pure functions of `rpc_pages2.rs` to reuse: `known_icon_color` (363), `known_abilities` (380), `encode_cursor` (1309) and `decode_cursor` (1319) as a pattern only (they take the memory record). `normalize_title` (316) differs from TS in three points: see Traps.
- Contract types in `crates/contracts/src/artifacts.rs`: `PageSummary` (913), `PagesListInput` (1306), `PagesListOutput` (1321), `PageRenameInput` (1338), `PagePinInput` (1359), `PageIdOnlyInput` (1365).
- Files: `bins/api/src/artifact_storage.rs` `LocalArtifactStorage::{from_env, remove_bytes}`.

## Tables

- `pages`: `id, spaceId, userId` text; `botId, groupId, memberUserId` text null; `title` text; `icon, iconColor` text null; `visibility` text (`private`, `people`, `link`); `shareTokenHash`, `shareSecretId` text null, both unique; `pinnedAt` null; `currentVersion` int; `createdAt`, `updatedAt`. `updatedAt` has no trigger: the code sets it.
- `sidebar_pins`: `id, spaceId, userId, pageId, collectionId, position` (double), `createdAt`; unique `(userId, pageId)`.
- `page_images`: `pageId, spaceId, storageKey`. `page_grants`: `pageId, userId`. `secrets`: `id`. `user` (table name `"user"`): `deactivatedAt`, `emailVerified`.
- Nothing here is sealed except file bytes and `secrets.ciphertext`; this package opens neither.
- Deleting the page row deletes `page_versions`, `page_images`, `page_grants`, `page_comments` with their `page_revision_requests`, `page_reader_states`, `page_apps` and `sidebar_pins` (foreign keys, `ON DELETE CASCADE`). Do not delete them in code. Not deleted with it: the image files and the `secrets` row.
- A pin names a page **or** a collection, never both or none (check `sidebar_pins_target_xor_check`).
- Row security: `pages`, `page_versions`, `page_images`, `sidebar_pins` and `secrets` can be read with the tenant settings of the owner. `page_grants`, `page_comments`, `page_revision_requests`, `page_reader_states` and `page_apps` have **only a system policy**: with tenant settings they look empty and cannot be written. Every package of this area reads and writes them with the system settings and puts the access rule into the SQL.

## Behaviour

Lines are in `/home/michel/projects/rakazo/apps/api/src/content/pages.ts` unless another file is named.

| Id | Rule | TS |
|---|---|---|
| L1 | `list` input is strict: `botId?`, `groupId?`, `cursor?` (at most 500 characters), `limit?` 1 to 60 (default 30), `query?` trimmed, 1 to 200 characters. | packages/contracts/src/artifacts/artifacts-rpc.ts:210-219; 47, 172 |
| L2 | Only pages with `spaceId` and `userId` of the caller. | 176-178 |
| L3 | `groupId` given → that group. `botId` given without `groupId` → that bot **and** `groupId IS NULL`. Both given → both must match. | 179-180 |
| L4 | `query` matches anywhere in the title, ignoring case; `%`, `_` and `\` in it are literal. A query with a NUL character answers `{items: [], nextCursor: null}` without a database call. | 175, 182-184 |
| L5 | Order: `pinnedAt` descending with nulls last, `updatedAt` descending, `id` descending. | 189 |
| L6 | Read `limit + 1` rows; `nextCursor` is set only when the extra row exists and names the last row returned. | 190-196 |
| L7 | Cursor = base64url without padding of `{"pinnedAt": <ISO or null>, "updatedAt": <ISO>, "id": <id>}` in this key order, ISO with exactly three fraction digits and `Z`. | 130-139 |
| L8 | A cursor that does not decode, is not JSON, has no string `id`, an `id` with NUL, or an unreadable date: 400 `BAD_REQUEST` "Invalid page list cursor". The cursor is checked before the NUL rule of L4. | 124-128, 141-152, 173-175 |
| L9 | After a cursor with `pinnedAt` null: only unpinned pages, then `(updatedAt, id)` smaller. With a `pinnedAt`: unpinned pages, or an earlier `pinnedAt`, or the same `pinnedAt` with `(updatedAt, id)` smaller. | 155-165 |
| S1 | Summary: `id, title, botId, groupId, visibility, currentVersion, pinned` (`pinnedAt` not null), `icon`, `iconColor`, `createdAt`, `updatedAt`. | 73-88 |
| S2 | A stored `visibility` other than `link` or `people` is answered as `private`. An unknown `iconColor` is answered as `null`. | 79-84 |
| R1 | `rename` title: every run of control characters, U+2028, U+2029 and JavaScript white space becomes one space, then trim, then 1 to 200 UTF-16 units. Otherwise the generic validation answer. | packages/contracts/src/artifacts/pages.ts:60-63 |
| R2 | `rename` sets `title` and `updatedAt` = now and answers the summary. Versions keep their own title. | 263-282 |
| R3 | After the commit: signal the page (G1). | 280 |
| P1 | `pin`: `pinnedAt` is written only when its state differs: pin sets now, unpin sets null. A page that is already pinned keeps its time. `updatedAt` never changes. | 302-309 |
| P2 | `pinned: true` also makes sure a `sidebar_pins` row of the caller exists: position = highest position of the caller's pins in this space + 1024, first 1024. | 311-336 |
| P3 | With 200 pins of the caller in this space a new row is refused: 400 `BAD_REQUEST` "At most 200 sidebar pins are allowed", and `pinnedAt` stays as it was. | 317-322; apps/api/src/content/sidebar-pins.ts:7-14 |
| P4 | `pinned: false` deletes the caller's pin row of this page in this space. | 338-343 |
| P5 | Signals after the commit: the page (G1) only if `pinnedAt` changed; kind `pins` to the space only if a pin row was added or removed. | 347-350 |
| D1 | `remove` deletes the page, everything that hangs on it, and the `secrets` row named by `shareSecretId` as it is **inside** the transaction. | 515-543 |
| D2 | Before the delete, in the same transaction, read the `userId` of every grant and the `storageKey` of every `page_images` row. | 521-527 |
| D3 | After the commit: remove each image file (each failure is logged and ignored), then signal kind `pages` to the owner and to every former grantee with a user id. | 544-547, 636-646 |
| D4 | Answer `{ok: true}`. A page that another request removed meanwhile answers like an unknown one. | 94-104, 529-534 |
| G1 | Signal of a page: kind `pages` to the scope `pages:<userId>` of the owner and, only if `visibility` is `people`, of each grantee whose account is not deactivated and has a verified address; each user once. | packages/db/src/pages/page-collaboration.ts:8, 15-21, 23-55, 62-63 |
| G2 | A failed signal is logged and never fails the call. | packages/db/src/pages/page-collaboration.ts:30-54; packages/db/src/spaces/space-changes.ts:23-36 |

## Access

- Every procedure: a signed-in member of the actor's space (`Tenant::begin`). Only the **owner** of the page (`pages.userId` = caller, `pages.spaceId` = actor's space) reaches it; a space owner has no extra right. A page of another member, of another space or an unknown id: the missing-resource answer of `IsolationError` (404 `NOT_FOUND`, as `rpc_pages2.rs` `isolation_not_found` builds it). TS 106-113.
- A grantee sees a page only through `pageReviews/*`; `pages/rename`, `pin` and `remove` answer 404 to them.

## Transactions and order

1. `list`: one statement inside `Tenant::begin`.
2. `rename`: begin → `UPDATE … WHERE id AND "spaceId" AND "userId" RETURNING` → commit → G1. No row → 404.
3. `pin`: begin → the advisory lock of MEM-1 (`pg_advisory_xact_lock(hashtextextended('sidebar-pins:' || spaceId || ':' || userId, 0))`) → page row `FOR UPDATE` with the owner condition → update → pin row → commit → signals. Same order as MEM-1, so the two never wait on each other.
4. `remove`: begin → page row `FOR UPDATE` with the owner condition → `enter_system` (Build step 2) → D2 → page (`DELETE … RETURNING "shareSecretId"`) → secret → commit → files → signals. The page lock is the one that PAG-2, PAG-3 and PAG-8 take (`packages/db/src/pages/page-collaboration.ts:57-60`).
5. Reading grants and accounts for G1 and D3 needs the system settings: `enter_system` in the open transaction after the owner condition has matched, or a short transaction of its own with `begin_system`. An empty list of grants without the system settings is not a result.

## Build steps

1. `crates/db/src/pages/access.rs`: `pub struct PageRow {…summary columns, share_secret_id}`; `pub async fn owned(tx, tenant, page_id) -> Result<Option<PageRow>, sqlx::Error>`; `pub async fn lock_owned(tx, tenant, page_id)` (the same with `FOR UPDATE`); `pub async fn lock(tx, page_id)` (id only, for PAG-3).
2. In the same file `pub async fn begin_system(pool, reason: &str, bypass_key: &str) -> Result<Transaction, sqlx::Error>`: a READ COMMITTED transaction with `LOCAL_SETTINGS_SQL` bound from `settings_for(Some(&DbContext::system(reason)), bypass_key)`, and with time zone UTC. Follow `bins/api/src/auth_session_space_pg.rs:147-180`, including its check that the bypass is active when the login is subject to row security. If T6 or another area already brought such a helper, use that one and say so. Give it a variant with `REPEATABLE READ, READ ONLY` for PAG-3. Beside it `enter_system(tx, bypass_key)` for a transaction that is already open (`SYSTEM_IN_TRANSACTION_SQL` in `crates/db/src/row_security.rs`). BIL-2 makes the same helpers in `billing/system.rs`: use them when they are in main.
3. `crates/db/src/pages/signals.rs`: `pub async fn page_users(tx, page_id) -> Vec<String>` (G1, distinct), `pub async fn signal_users(pool, user_ids)`, `pub async fn signal_page(pool, bypass_key, page_id)`; all through `space_changes::publish(pool, &pages_scope(user), SpaceChangeKind::Pages)`.
4. `crates/db/src/pages/library.rs`: `PagesRepository { pool, bypass_key }` with `list(tenant, &ListPages)`, `rename`, `pin(tenant, page_id, pinned) -> PinOutcome { page, page_changed, pins_changed }`, `remove(tenant, page_id) -> Removed { image_files: Vec<(space_id, storage_key)>, users: Vec<String> }`, error enum `PageError { Tenant(TenantError), NotFound, PinLimit, InvalidCursor, Database(sqlx::Error) }`. Check: unit tests for the cursor (L7 to L9) and the LIKE escape.
5. `bins/api/src/pages_pg/mod.rs`: `pub(crate) struct PagesPg {…}` (repository, file storage, web origin, key ring) and `pub(crate) fn router(state: Arc<PagesPg>) -> Router` with one POST route for each of the 24 names: `pages/{list,get,rename,setVisibility,pin,remove,ask,readSource,followSource}`, `pageReviews/{list,get,grants,grant,revoke,comments,comment,resolve,askRevision,draft,publish,image,saveState}`, `pageApps/{install,remove}`. One `match` on the name calls the connected handler. A name that is not connected yet answers exactly what the allow list of `pg_procedures.rs` answers for an unconnected name; it never reaches a memory store. In `app.rs`, PostgreSQL mode merges this router **instead of** `rpc_pages2::router()`, and `rpc_registry_fill` is built without its four routes; memory mode stays as it is. Check: the router builds in both modes (Axum stops on a route that is mounted twice).
6. `bins/api/src/pages_pg/library.rs`: parse, call, map, signal.

## Acceptance tests

`bins/api/tests/pg_pages_acceptance.rs`, fixture `support::with_area`, all `#[ignore = "requires TEST_DATABASE_URL"]`. Insert pages with SQL and fixed times, parents first (space, user, bot, group, secret, then page).

1. Five pages, two pinned at different times, two with equal `updatedAt`: order of L5; `limit: 2` three times walks all five once and ends with `nextCursor: null`; the same after `restart()`. (L5-L7, L9)
2. Cursor between a pinned and an unpinned page, and between two pages with the same `pinnedAt`. (L9)
3. Broken cursors: not base64, not JSON, `id` missing, NUL in `id`, date "x": exact 400. A broken cursor together with a NUL query is still 400. (L8, L4)
4. `botId` alone leaves out the bot's group pages; `groupId` alone; both. (L3)
5. Titles `50% off`, `50 off`, `a_b`, `axb`: queries `%`, `_` and `50%` match literally and ignoring case. (L4)
6. Limits: `limit` 0 and 61, an empty and a 201-character query, an unknown key. (L1)
7. Stored `visibility` "other" and `iconColor` "mauve". (S2)
8. Rename with line breaks, tabs and U+2028 gives one line; 200 units pass, 201 and white space only are refused; `updatedAt` moves; the version row keeps its title. (R1, R2)
9. Pin twice: one pin row, position highest + 1024, `pinnedAt` and `updatedAt` unchanged by the second call; unpin removes both; a page with `pinnedAt` but no row gets a row. (P1, P2, P4)
10. 200 pins by SQL: the exact refusal, `pinnedAt` still null. Two concurrent pins of one page: one row, two good answers. (P3)
11. Remove a page that has versions, images, grants, comments with requests, reader state, an app, a pin and a share secret: all rows gone without a delete of their own in the code, image files and the `secrets` row gone, the other page of the owner untouched. A missing image file does not fail the call. (D1-D4)
12. A `PgListener` sees `pages` for the owner after rename, pin, remove; for a verified active grantee of a `people` page; not for a deactivated or unverified one; `pins` for the space only when a row changed. (G1, P5, R3)
13. Another member, a grantee, the other space, an outsider, a former member and a signed-out caller on all four: refused, rows unchanged.

## Traps

- `normalize_title` (316) counts `char`s, Rust's `is_whitespace` does not contain U+FEFF and contains U+0085, and its message is its own. TS counts UTF-16 units and folds U+FEFF; a failure is the generic validation answer. Write `fold_title` new in `library.rs` and leave the memory function alone.
- `ORDER BY "pinnedAt" DESC` puts nulls first in PostgreSQL: write `NULLS LAST`.
- The time columns are `timestamp(3)` without a zone: they hold exactly the milliseconds of the cursor, so a plain comparison is right. Bind a cursor time as UTC without a zone (`$n::timestamptz AT TIME ZONE 'UTC'`), and read with `utc_timestamp`. A time is rounded when it is stored: answer the value that `RETURNING` gives, not the one that was bound.
- `pages.pin` and `pins/pin` write the same two places. Use MEM-1's function for the pin row if it offers one that takes an open transaction.
- Signals run after the commit and on the pool.

## Open points

- TS does not lock the pin count, so it can pass 200 in a race. The advisory lock makes the limit exact; the answers stay the same.
- TS also asks a configured remote secret store to forget the link token after a delete (`packages/adapters/src/secrets/vault/page-share-secrets.ts:10-25`). Rust has only the local store, where deleting the row is the whole work. If the saved-keys area adds a remote store, PAG-2's `forget_share_secret` is the place to call it, and `remove` must call that function; until PAG-2 exists, `remove` only deletes the row.
