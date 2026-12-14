# MEM-2 · Collections and their records

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (space signal, and the pins that archiving removes). Shares `artifacts_pg.rs` with PAG-4, PAG-6 and PAG-19: never run beside them. |
| Grade | **A** |
| Size | 10 procedures; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/db/src/collections.rs`, `crates/db/src/collection_records.rs`, `bins/api/src/rpc_collections_pg.rs`, `bins/api/tests/pg_collections_acceptance.rs`; edit `bins/api/src/artifacts_pg.rs` (only the ten `/rpc/collections/*` routes, the constructor if it needs the key ring, and the header comment) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod collections;` `pub mod collection_records;` · `bins/api/src/lib.rs`: `mod rpc_collections_pg;` · `bins/api/src/pg_procedures.rs`: the ten names below |

## Scope

`collections/list`, `get`, `create`, `update`, `archive`, `records/list`, `records/save`, `records/archive`, `records/relations`, `records/activities`. Also the repository function that finds or creates a system collection, which the calendar and meetings areas call.

Not in it: `pins/*` (MEM-1); `calendar/*` (calendar area, uses `ensure_system`); the bot tools over collections (MEM-16, uses this repository with a bot actor).

## Today in Rust

- Routes are mounted in `bins/api/src/artifacts_pg.rs:951-960` and go to the process-wide `Artifacts2Store`.
- In-memory logic to copy into the repository where it agrees with TS: `bins/api/src/rpc_artifacts2.rs` `normalize_record_key` (1487), `record_display_title` (1525), `record_matches_query` (1549), `records_save` (1636), `apply_record_keys` (1767), `apply_record_relations` (1828), `records_relations` (1900). It differs from TS in trimming and prefix removal (see Traps): TS wins.
- Contract types: `rakazo_contracts::artifacts` (`Collection`, `CollectionRecord`, inputs).
- Sealing: `rakazo_auth::content_crypto::{seal_json, seal_text, search_tokens, query_search_tokens, SearchTokenDomain, ContentLocation}`, `rakazo_auth::content_rows::strings_in`, `rakazo_db::content_read::open_json`, `rakazo_db::space_keys::{ensure_current_key, load_space_keys, SharedKeyRing}`.

## Tables

- `collections`: `id, spaceId, name, icon, iconColor, createdByBotId, createdByUserId, memberUserId, kind` text; `fields, views` jsonb; `archivedAt, createdAt, updatedAt`. Unique index `collections_spaceId_kind_memberUserId_key` on `("spaceId", kind, "memberUserId")`, `NULLS NOT DISTINCT`, `WHERE kind IS NOT NULL`.
- `collection_records`: `id, collectionId, spaceId` text; `values` jsonb **sealed**; `startsAt, endsAt` null; `allDay` bool; `searchTokens` int[]; `createdByBotId, createdByUserId, archivedAt, createdAt, updatedAt`.
- `collection_record_keys`: `id, spaceId, collectionId, recordId, kind, value`; unique `(collectionId, kind, value)`.
- `collection_record_relations`: `spaceId, fromRecordId, fieldId, toRecordId`; primary key `(fromRecordId, fieldId, toRecordId)`.
- `collection_record_activities`: `id, spaceId, recordId, memberUserId, kind, sourceId, occurredAt, createdAt`.
- `sidebar_pins`: deleted when a collection is archived.

`values` is sealed with location table `collection_records`, column `values`, row id = record id, owner = **`collectionId`**, no readable keys beside the sealed copy (`packages/db/src/encryption/content-encryption.ts:175-181`; `content-keys.ts:210`). `searchTokens` are the tokens of all strings inside `values` with prefixes and without Han pairs: `search_tokens(key, "", &strings_in(values), false)` (`content-encryption.ts:500-520`). The keys in `collection_record_keys` are plain.

## Behaviour

Lines are in `/home/michel/projects/rakazo/packages/db/src/artifacts/collections.ts` (short: C) unless another file is named. Input limits are in `packages/contracts/src/artifacts/collections.ts` (short: K).

| Id | Rule | TS |
|---|---|---|
| C1 | Every procedure first needs the lab "collections": allowed when the deployment's labs contain `collections` or the signed-in user's labs do; otherwise 403 `FORBIDDEN` "Collections is not enabled for this account". | `apps/api/src/routes/context.ts:746-752` |
| C2 | A collection is visible when it is in the actor's space and `memberUserId` is null or the caller. Anything else: 404 "Collection not found". | C 90-97, 258 |
| C3 | `list`: optional `{includeArchived}`; archived ones only when true; order `updatedAt` descending. Each has `recordCount` = unarchived records, and `pinned` = the caller has a pin on it. | C 268-301 |
| C4 | `get` returns archived collections too, with `recordCount` and `pinned`. | C 303-335 |
| C5 | `create` limits: `name` trimmed 1-120; `icon` trimmed ≤ 40 or null; `iconColor` a known colour or null; `kind` trimmed 1-60 or null; `fields` 1-60; `views` ≤ 20. Field: `id` and `name` trimmed 1-80, a type of the list, ≤ 50 options with `id`, `label` 1-80 and `color` ≤ 40. View: `id`, `name` 1-80, type, field ids ≤ 80, ≤ 60 visible ids. Trimmed values are what is stored. | K 8-50, 127-135; `sidebar-pins.ts:5` |
| C6 | No `views`, or an empty list: table "Table" (id `table`); then, if a field has type `select`, a board "Board" (id `board`) grouped by the first such field; then list "List" (id `list`). | C 99-107, 343 |
| C7 | `memberOnly: true` stores the caller in `memberUserId`. `createdByUserId` is the caller, `createdByBotId` null. | C 344-356 |
| C8 | The same `kind` again for the same owner (shared, or the same member), archived ones included: 409 `CONFLICT` "A collection with this kind already exists". Collections without a kind never conflict. | C 368-371 |
| C9 | `create` answers with `recordCount` 0 and `pinned: false`. | C 360-367 |
| C10 | `update`: the collection must be visible and unarchived (400 "Collection is archived"). Only given fields change; `null` clears `icon` and `iconColor`. An empty `views` list is stored as empty. The answer has `recordCount` and **no** `pinned` key. | C 376-400; K 138-145 |
| C11 | `archive`: `archived` defaults to true; works on an archived collection. The collection of kind `calendar` cannot be archived: 400 "System calendar collection cannot be archived"; restoring it is allowed. | C 402-415; `apps/api/src/routes/collections.ts:50` |
| C12 | Archiving deletes **every** member's pins of it in the same transaction. Restoring does not bring pins back. The answer has no `pinned` key. | C 416-437 |
| C13 | Unreadable `fields` or `views` in a row are answered as `[]`, unreadable record values as `{}`, with a logged warning that names table, column and id only. A sealed value that cannot be opened is an error, not `{}`. | C 109-134 |
| C14 | `records/list`: `query` trimmed ≤ 200, `limit` 1-500 default 200, `includeArchived`. The collection must be visible and unarchived. | C 513-525; K 148-153 |
| C15 | Without a query: order `updatedAt` desc, `id` desc, `limit` rows. `keys` ordered by kind, then value. | C 527-540 |
| C16 | With a query: candidates are rows whose `searchTokens` contain all prefix tokens of the query under any key version of the space, or which have a key whose value contains the query, ignoring case. If no key gives a token (a one-letter query, or a space without keys) every row is a candidate. | C 542-556 |
| C17 | Candidates are read in the order of C15 in pages of 200 and at most 2,000 in total. Each is opened and kept if a string value, a string in an array value, or a key value contains the lowercased query. Reading stops at `limit` hits. | C 497-511, 558-591 |
| C18 | `records/save` limits: `values` any object; `startsAt`, `endsAt` ISO or null; ≤ 50 keys with kind of the list and value trimmed 1-255; relations: field id → ≤ 100 ids. | K 156-166 |
| C19 | From `values` the keys `startsAt`, `endsAt`, `allDay` and every id of a `relation` field are dropped. | C 155-168 |
| C20 | Keys are normalised: email lowercased; domain lowercased, without a leading `http://` or `https://`, then without a leading `www.`, cut at the first `/`; handle lowercased without leading `@`s; phone without whitespace, `(`, `)`, `.`, `-`; source as it is. All are trimmed first. An empty result: 400 "Invalid <kind> key value". Equal pairs count once. | C 68-88, 606-615 |
| C21 | Without `recordId`, a record of this collection that has one of the keys is the target (matched by key). | C 621-634 |
| C22 | A target is updated: given values are merged over the stored ones, key by key; a date or `allDay` changes only when given; matched by key or `unarchive: true` clears `archivedAt`. `recordId` not in this collection: 404 "Record not found". A record named by id stays archived without `unarchive`. | C 651-693 |
| C23 | Otherwise a record is created, `allDay` default false. | C 694-712 |
| C24 | When the resulting start and end are both set and the end is earlier: 400 "End date must not precede start date". Equal is allowed. The check uses the merged dates. | C 677-679, 697-699 |
| C25 | Keys: not given → untouched. Given with `recordId` → replace all. Matched by key → add the missing ones, keep the others. New record → insert all. A key that another record of the collection holds: 409 "Another record already uses one of these keys", nothing saved. | C 714-746 |
| C26 | Relations: not given → untouched. For each given field: an id that is not a relation field → 400 `Unknown relation field "<id>"`; the record itself is dropped from its targets; each target must be unarchived, in an unarchived collection visible to the caller, and in `targetCollectionId` when the field names one, else 400 `One or more linked records for "<field name>" are invalid`; then the field's links are replaced. An empty list removes them. | C 748-796 |
| C27 | `records/archive`: `archived` default true. Needs a visible, unarchived collection; unknown record: 404 "Record not found". | C 811-835; K 169-173 |
| C28 | `records/relations`: outgoing links first, then incoming. A link is left out when the other record or its collection is archived, or its collection is another member's. Each: `fieldId, direction, recordId, collectionId, collectionName, title`. | C 837-931 |
| C29 | `title` = the first non-blank string, trimmed, of: the primary field, `title`, `name`, the text fields in order; else "Untitled". | C 136-153 |
| C30 | `records/activities`: the 100 newest by `occurredAt`, with `memberUserId` null or the caller: `id, recordId, kind, sourceId, occurredAt, createdAt`. | C 933-966 |
| C31 | Signals after the commit: `collections` after create, update, archive, record save and record archive; `pins` too after archiving (not after restoring). | C 366, 398, 433-436, 807, 833 |
| C32 | `ensure_system(actor, kind, name, icon, member, fields, views)`: returns the collection of that kind and owner, un-archives it if needed, creates it if missing; two callers at once get the same one. | C 440-495 |

## Access

Signed-in member of the actor's space plus C1 on every procedure. All members, not only owners, may change shared collections; a private one only its member. The repository takes an actor with `bot_id: Option`, `space_only: bool` and `private_writes_only: bool` (C 34-40, 94, 262-264, 345, 892-897, 950): `space_only` sees only shared collections and no pins; `private_writes_only` may write only private ones (403 "Private chats can only modify private collections") and creates private ones. The handlers pass `None, false, false`; MEM-16 uses the others. Build and test them here.

## Transactions and order

- `create` and `ensure_system` with a kind: `INSERT … ON CONFLICT ("spaceId", kind, "memberUserId") WHERE kind IS NOT NULL DO NOTHING RETURNING …`. No row came back: `create` answers C8; `ensure_system` reads the existing row in the same transaction and un-archives it if needed (C32). No extra lock: the index decides.
- `archive`: collection row `FOR UPDATE` → update → delete pins → commit.
- `records/save`: one transaction: collection row `FOR SHARE` (archiving waits) → key lookup → record row `FOR UPDATE` → open, merge, seal, update with new `searchTokens` → keys → relations → read keys → commit. Two saves of one new key at once: the second insert of the key waits, then conflicts. Roll back and run the whole save once more: now it matches by key (C21). A second conflict is C25's answer.
- The space's current data key is fetched with `ensure_current_key` **before** the transaction. Opening uses the transaction's connection.
- `updatedAt` is set by the code to now (millisecond precision) on every update of a collection or record.

## Build steps

1. `crates/db/src/collections.rs`: `CollectionActor`, `Collections { pool }` with `list, get, create, update, archive, ensure_system`, and `require_visible(tx, actor, id, allow_archived, for_write)`; `CollectionError` with one variant per message above.
2. `crates/db/src/collection_records.rs`: `CollectionRecords { pool, keys: Option<SharedKeyRing> }` with `list, save, archive, relations, activities`, plus the pure functions of C19, C20, C29 with unit tests.
3. `bins/api/src/rpc_collections_pg.rs`: validation of C5, C14, C18 with the contract types, lab check C1 (read the user's labs from `ActorContext.user_labs`, the deployment's labs from the configuration that the other lab checks use), dispatch, signals through MEM-1.
4. `artifacts_pg.rs`: the ten routes call step 3. If nothing in that file uses `Artifacts2Store` any more (MEM-1 is merged), remove the `fallback` field and correct the header. Leave `list_space` as it is.

## Acceptance tests

`bins/api/tests/pg_collections_acceptance.rs`.

1. Create with defaults and a select field: views are table, board grouped by that field, list; answer has `recordCount` 0, `pinned` false. Same after `restart()`. (C5, C6, C9)
2. Two shared collections of kind `crm`: the second 409, also after archiving the first, also when both are sent at once; a private one of the same kind is allowed. (C7, C8)
3. List order by stored `updatedAt`, archived only on request, record count without archived records, pinned per caller. (C3, C4)
4. Update a name only; clear the icon with null; update while archived gives the exact message. (C10)
5. Archive: two members' pins are gone, listeners see `collections` and `pins`; restore brings the collection back without pins; kind `calendar` is refused. (C11, C12, C31)
6. The TS example: org with key `https://www.Acme.com/about` is stored as `acme.com`; a person with `Grace@Acme.com` and `@GraceH`, linked to the org; the org's relations show one incoming link with the person's title; archive the person, the list is empty; save with `grace@acme.com` revives the same id and merges the name. (C20-C22, C25, C28, C29)
7. The stored `values` column contains no plain text, `searchTokens` is not empty, and a row sealed by the TS layout (build it with the shared sealing functions) is answered. (Tables)
8. Search: by a word prefix in a value, by a string in an array, by part of a key, with a one-letter query, with `limit` 1; a value that only matches inside a number is not found. (C16, C17)
9. Dates: end before start on create, and on update where only the end is sent. (C24)
10. Keys: replace by id, add by match, conflict with another record leaves both records unchanged; two concurrent saves of the same new key give one record. (C25)
11. Relations: unknown field, archived target, target in another member's private collection, wrong `targetCollectionId`, self link dropped, empty list clears. (C26)
12. Another member's private collection: 404 on all ten; its record as a link source is not shown. (C2, C28)
13. Foreign space id, outsider, former member, signed out: refused with unchanged rows. Without the lab: C1's answer on all ten.
14. Activities: 101 rows by SQL give 100, newest first; another member's private activity is absent. (C30)
15. Repository tests for `space_only` and `private_writes_only`, and for `ensure_system` called twice at once. (Access, C32)

## Traps

- The in-memory key functions are close to C20 but not the same; write them from C20. JavaScript's `trim` also removes U+FEFF: use `rpc_pg::trim`.
- `{...stored, ...given}` merges the first level only. A given `null` is stored as `null`, it does not delete the key.
- The key lookup of C21 finds archived records too. That is what revives them.
- With a content key the search must never fall back to SQL text matching on `values`: it is sealed.
- `contains` on key values must escape `%`, `_` and `\` of the query.
- Merging needs the opened values. If the key ring is missing and the row is sealed, the save fails; it never overwrites the row with only the new values.

## Open points

- TS writes plain `values` and empty tokens when sealing is switched off. The Rust rule of the repository applies: with a ring always seal; without one store plain, as the existing message writers do.
