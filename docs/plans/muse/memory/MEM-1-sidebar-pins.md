# MEM-1 · Sidebar pins (pages and collections) and the shared space signal

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the example area (scratchpad and trusted link sites) |
| Grade | **A** |
| Size | 4 procedures; about 450 new lines without tests |
| Files you may create or edit | create `crates/db/src/sidebar_pins.rs`, `crates/db/src/space_changes.rs` (see Build step 1), `bins/api/src/rpc_sidebar_pins_pg.rs`, `bins/api/tests/pg_sidebar_pins_acceptance.rs`; edit `bins/api/src/artifacts_pg.rs` (only the four `/rpc/pins/*` routes and the header comment) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod sidebar_pins;` `pub mod space_changes;` · `bins/api/src/lib.rs`: `mod rpc_sidebar_pins_pg;` · `bins/api/src/pg_procedures.rs`: `pins/list`, `pins/pin`, `pins/unpin`, `pins/reorder` |

## Scope

`/rpc/pins/list`, `/rpc/pins/pin`, `/rpc/pins/unpin`, `/rpc/pins/reorder` on PostgreSQL, and one shared function that tells the apps that something in a space changed.

Not in it: the collections themselves (MEM-2); `pages/*` procedures, including the older `pages/pin` which writes the same two places (pages area); message pins (done).

## Today in Rust

- `bins/api/src/artifacts_pg.rs:940-975` mounts the four routes and hands them to the process-wide `Artifacts2Store`.
- In-memory behaviour to compare with, not to call: `bins/api/src/rpc_artifacts2.rs` `pin_to_dto` (1991), `pins_list` (2049), `pin_target` (2060), `pins_pin` (2079), `pins_unpin` (2150), `pins_reorder` (2172).
- Contract types: `rakazo_contracts::artifacts` (`SidebarPin`, `SidebarPinTargetInput`).
- Reuse: `rakazo_db::tenant::Tenant::begin`, `rakazo_db::pg_row::new_row_id`, `rakazo_db::pg_timestamp`, `bins/api/src/rpc_pg.rs` (`tenant`, `input`, `output`, `tenant_error`, `storage_error`).

## Tables

`sidebar_pins`: `id` text, `spaceId` text, `userId` text, `pageId` text null, `collectionId` text null, `position` double precision, `createdAt`. Unique `("userId","pageId")` and `("userId","collectionId")`. Exactly one of `pageId` and `collectionId` is set (`sidebar_pins_target_xor_check`).

`pages`: read `id`, `title`, `icon`, `iconColor`, `botId`, `groupId`, `spaceId`, `userId`; write `pinnedAt` only. `page_grants`: `pageId`, `userId`. `users`: `emailVerified`, `deactivatedAt`. `collections`: `id`, `spaceId`, `name`, `icon`, `iconColor`, `kind`, `memberUserId`, `archivedAt`.

Nothing is sealed. Foreign keys: deleting a page, collection, user or space deletes its pins.

## Behaviour

All lines are in `/home/michel/projects/rakazo/apps/api/src/content/sidebar-pins.ts` unless another file is named.

| Id | Rule | TS |
|---|---|---|
| P1 | `list` input is optional: `null`, an empty body or `{includeCollections?: boolean}`. Default `false`. | `packages/contracts/src/artifacts/artifacts-rpc.ts:271-273`; 121 |
| P2 | `list` returns the caller's own pins in this space. Without `includeCollections` only pins of pages. | 122-129 |
| P3 | Order: `position` ascending, then `createdAt` ascending. Add `id` ascending as a last key so equal times are stable. | 131 |
| P4 | A pin of an archived collection is left out of every answer; its row stays. | 65, 133-136 |
| P5 | Answer shape: `id, pageId, collectionId, position, createdAt, page, collection`; every key is present and `null` where it does not apply. `page` = `id, title, icon, iconColor, botId, groupId`. `collection` = `id, name, icon, iconColor, kind`. | 46-83; `packages/contracts/src/artifacts/sidebar-pins.ts:7-42` |
| P6 | `iconColor` that is not one of the known page icon colours is answered as `null`. | 58, 77 |
| P7 | `pin` and `unpin` input is strict and names exactly one of `pageId` and `collectionId`. Both, none, or an unknown key: the generic validation answer. | `packages/contracts/src/artifacts/sidebar-pins.ts:24-31` |
| P8 | Pinning a page works only for a page with this `id`, the caller's `spaceId` **and** `userId` = the caller. Otherwise 404 `NOT_FOUND` "Item not found". | 148-153 |
| P9 | Pinning a page that is already pinned returns the existing pin, with its position, and adds no row. | 155-164 |
| P10 | Pinning a page sets `pages.pinnedAt` to now when it is null, also for an existing pin. A `pinnedAt` that is set stays as it is. | 160-162, 193-195 |
| P11 | A new pin gets `position` = highest position of the caller's pins in this space + 1024; the first one gets 1024. | 7, 169-174 |
| P12 | With 200 pins (pages and collections together, in this space) a new one is refused: 400 `BAD_REQUEST` "At most 200 sidebar pins are allowed". An existing pin is still returned. | 8-13, 165-168 |
| P13 | Pinning a collection works for an unarchived collection of the space whose `memberUserId` is null or the caller. Otherwise 404 `NOT_FOUND` "Collection not found". P9, P11 and P12 apply too. | 212-248 |
| P14 | Unpinning a page deletes the caller's pin and sets `pages.pinnedAt` to null on the caller's own page. Both are done even if only one of them was set. Always `{ok:true}`, also for an unknown or foreign page. | 275-299 |
| P15 | Unpinning a collection deletes the caller's pin. Always `{ok:true}`. | 301-313 |
| P16 | `reorder` input is strict: `pinIds`, 1 to 200 ids. | `artifacts-rpc.ts:276-278` |
| P17 | The same id twice: 400 "Duplicate pin id in order". | 334-337 |
| P18 | An id that is not the caller's pin in this space: 400 "Pin not found in this Space", and nothing moves. | 340-346 |
| P19 | The named pins get positions 1024, 2048, … in the given order. Pins not named keep theirs. | 347-352 |
| P20 | `reorder` answers all the caller's pins of the space, pages **and** collections, ordered and filtered by P3 and P4. | 353-368 |
| P21 | After the commit: `pin` (also when it already existed), an `unpin` that removed or cleared something, and every `reorder` signal `pins` to the space. An `unpin` that changed nothing signals nothing. | 111, 199, 258, 297, 311, 364 |
| P22 | Pinning or unpinning a **page** also signals `pages` to the scope `pages:<userId>` of the page's owner and, if the page's `visibility` is `people`, of each user in its grants whose account is active with a verified address. | 112; `packages/db/src/pages/page-collaboration.ts:8, 23-55, 62-63` |
| P23 | A signal is one `pg_notify('rakazo_events', …)` with `{"topic":"space-changes:<scope>","payload":"<kind>"}`. A failed signal is logged and never fails the call. | `packages/db/src/spaces/space-changes.ts:14, 23-36` |

## Access

All four need a signed-in member of the actor's space. `Tenant::begin` gives the answers for a missing membership and a paused space; map them with `rpc_pg::tenant_error`. Pins are personal: no role sees or changes another member's pins. A foreign page gives P8, a foreign collection P13, a foreign pin id P18.

## Transactions and order

1. `pin`: `Tenant::begin` → `pg_advisory_xact_lock(hashtextextended('sidebar-pins:' || spaceId || ':' || userId, 0))` → page row `FOR UPDATE` (or the collection row `FOR SHARE`) → existing pin → count → highest position → insert → `pinnedAt` → commit → signals. TS has no such lock and can pass 200 under a race; the lock makes P11 and P12 exact.
2. `unpin`: begin → page row `FOR UPDATE` → delete → clear `pinnedAt` → commit → signals.
3. `reorder`: begin → the same advisory lock → read the pins → update → read all → commit → signal.
4. Signals run after the commit on the pool, never inside the transaction.

## Build steps

1. `crates/db/src/space_changes.rs`. This package owns the function; ORG, MTG and PAG packages use it, so it takes **any** `SpaceChangeKind`, not only `pins`. If a function that publishes `space-changes:<scope>` already exists when you start (boards or another area may have brought one), use it, do not create this file, and say so.
   `pub async fn publish(pool: &PgPool, scope: &str, kind: SpaceChangeKind)` — builds the envelope of P23 with `serde_json`, waits at most `rakazo_db::error::CHECKOUT_TIMEOUT`, logs a failure with `tracing::warn!(class = "notification", …)`. The kind is the serde name of `rakazo_contracts::spaces::SpaceChangeKind`. Unit test: the envelope for `Pins`.
   `pub fn pages_scope(user_id: &str) -> String` → `pages:<userId>`.
2. `crates/db/src/sidebar_pins.rs`: `pub struct SidebarPins { pool: PgPool }` with `list(tenant, include_collections)`, `pin_page(tenant, page_id)`, `pin_collection(tenant, collection_id)`, `unpin_page`, `unpin_collection` (both return whether something changed), `reorder(tenant, &[String])`, `page_signal_users(page_id) -> Vec<String>`; error enum `SidebarPinError { Tenant(TenantError), PageNotFound, CollectionNotFound, Limit, DuplicateId, UnknownPin, Database }`. Give the pin writes a form for an open transaction, `pin_page_in(tx, …)` and `unpin_page_in(tx, …)`: PAG-1 uses them for `pages/pin`. One row type with the joined page and collection columns and one mapping function used by all five readers.
3. `bins/api/src/rpc_sidebar_pins_pg.rs`: `pub(crate) async fn dispatch(repo, actor, procedure, input) -> Result<Value, RpcError>`; parse, call, map errors, signal.
4. `artifacts_pg.rs`: the four `pins` routes call step 3. The `fallback` field stays while the collection routes still use it; if MEM-2 is already merged and nothing else uses it, remove it. Leave `list_space` in that file as it is. The memory router (`rpc_artifacts2`) stays as it is. Check: in PostgreSQL mode no code path from `/rpc/pins/*` reaches `Artifacts2Store`.

## Acceptance tests

`bins/api/tests/pg_sidebar_pins_acceptance.rs`, fixture `support::with_area`, all `#[ignore = "requires TEST_DATABASE_URL"]`. Insert pages and collections with SQL.

1. Owner pins page A then B; `list` gives A, B with positions 1024 and 2048 and every key of P5; pinning A again returns the same id and no third row; both pages have `pinnedAt`. Same list after `restart()`. (P2, P3, P5, P9, P10, P11)
2. `pinnedAt` null and an existing pin: pinning fills `pinnedAt`. A `pinnedAt` of last year is unchanged after a pin. (P10)
3. Reorder `[B, A]` gives B, A; a third pin not named keeps its position; duplicate id, foreign id and unknown id give the exact messages and change no row. (P17-P20)
4. Pin a shared collection, the caller's own private one, another member's private one (404), an archived one (404), one of the other space (404). (P13)
5. `list` without the option leaves collections out, with it they are in; archiving the collection by SQL removes it from both answers while the row stays. (P1, P2, P4)
6. Another member cannot pin the owner's page (404 "Item not found"); their `unpin` of it answers `{ok:true}` and changes neither the pin nor `pinnedAt`. (P8, P14)
7. 200 pins by SQL: pin 201 is refused with the exact message, an already pinned page still answers. Then 199 pins and two concurrent pins of different pages: exactly one succeeds. (P12)
8. Two concurrent pins of the same page: one row, both answers carry its id. (P9)
9. Input: both ids, no id, an extra key, 0 and 201 ids in `reorder`. (P7, P16)
10. Unknown `iconColor` in the row is answered as `null`. (P6)
11. A `PgListener` sees `pins` for the space after pin, unpin and reorder, none after an unpin that changed nothing; `pages` for the owner and for a verified active grantee of a page with visibility `people`, none for a deactivated grantee. (P21-P23)
12. Outsider, former member and signed-out caller are refused on all four, with unchanged rows.

## Traps

- TS catches a unique violation inside the transaction. In PostgreSQL that transaction is already aborted. Use `INSERT … ON CONFLICT DO NOTHING RETURNING` and then read the row.
- `position` is a float in JSON (`1024`, not `"1024"`); `serde_json` writes `1024.0` for an `f64`. Both parse to the same number in JavaScript; keep `f64`.
- `unpin` must look at both effects: a page with `pinnedAt` set and no pin row still counts as a change.
- The page owner is `pages."userId"`. A member with a grant or a bot's page is not enough.

## Open points

- TS answers "Not a member of this Space" (403) for a lost membership; its sign-in step already refuses such a session earlier, so the shared tenant answer is used here.
