# PAG-3 · Page review: people with access, comments, saved values

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1, PAG-2 (pictures, reader state) |
| Grade | **C** (who may read a page across spaces) |
| Size | 10 procedures; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/db/src/pages/review.rs`, `crates/db/src/pages/grants.rs`, `crates/db/src/pages/comments.rs`, `bins/api/src/pages_pg/review.rs`, `bins/api/tests/pg_page_review.rs`; edit `crates/db/src/pages/mod.rs`, `bins/api/src/pages_pg/mod.rs` (ten `match` arms) |
| Shared lines | `pg_procedures.rs`: `pageReviews/list`, `get`, `grants`, `grant`, `revoke`, `comments`, `comment`, `resolve`, `image`, `saveState` |

**Before the run**, Ari or Opus writes `bins/api/tests/pg_page_review_acceptance.rs` with cases 1 to 14 below. Deep review after the run.

## Scope

`/rpc/pageReviews/{list, get, grants, grant, revoke, comments, comment, resolve, image, saveState}`.

Not in it: `askRevision`, `draft`, `publish` and the job (PAG-8); switching the visibility (PAG-2).

## Today in Rust

Memory only. `bins/api/src/rpc_pages2.rs`: `review_access` (1160), `can_request_revision` (1205), `cancel_pending_requests` (1361); `bins/api/src/rpc_registry_fill.rs`: `page_reviews_list` (1668), `page_reviews_comments` (1708). Contract types from `PageReview` (1063) to `PageSaveStateInput` (1512) in `crates/contracts/src/artifacts.rs`. Use PAG-1 `access.rs` and `signals.rs`, PAG-2 `images.rs` and `reader_state.rs`.

## Tables

- `page_grants`: `id, pageId, recipientEmail` (lower case), `userId` null, `bound` bool, `firstVersion` int; unique `(pageId, recipientEmail)`. `bound` stays true after the bound account was deleted: the foreign key then sets `userId` to null.
- `page_comments`: `id` (a hash, see C5), `pageId, authorId` null, `version, section, sectionOccurrence` null, `body, createdAt, resolvedAt` null.
- `page_revision_requests`: `id, commentId, retryOf, requesterId, consentSpaceId, grantId, status` (`pending`, `ready`, `published`, `failed`, `cancelled`), `createdAt, draftSource, draftCode, resultVersion`. `grantId` has **no** foreign key: deleting a grant does not touch its requests, so N8 and N6 cancel them in code. A deleted comment or page takes its requests with it.
- `page_comments.authorId` becomes null when the account is deleted.
- `page_reader_states`, `page_versions`, `page_images`, `pages`: PAG-1, PAG-2. `"user"`: `id, name, email, emailVerified, deactivatedAt`. `space_members`: `spaceId, userId`. `bots`: `id, spaceId, archivedAt`.
- All plain text. Grants, comments, requests and reader states are visible only with the system settings (PAG-1, Tables).

## Behaviour

Lines are in `/home/michel/projects/rakazo/apps/api/src/content/page-collaboration.ts` unless another file is named. "Verified account" = `emailVerified` true and `deactivatedAt` null (packages/db/src/pages/page-collaboration.ts:62-63).

| Id | Rule | TS |
|---|---|---|
| A1 | Owner access: `pages.userId` = caller, `pages.spaceId` = the caller's present space, caller not deactivated and still a member of that space. | 45-67; packages/db/src/pages/page-collaboration.ts:91-102 |
| A2 | Reviewer access: `visibility` is `people` and a grant with `userId` = caller exists, the caller's account being a verified one. The caller's present space does not matter. With several grants, the one with the smallest `firstVersion`, then `id`, counts. | 35-43, 58-70 |
| A3 | An owner who looks at the page from another of their spaces is not the owner there; a grant to oneself is never made (N4). | 47, 67-69 |
| A4 | No access: the missing-resource answer (404), the same as for an unknown id. | 66, 69 |
| L1 | `list`: pages with reviewer access (A2) only, not the caller's own. `{id, title}`, `id` descending, 40 a page; `nextCursor` = last id returned when there are more; `cursor` = `id` below it. | 26, 40-43, 104-117 |
| V1 | `get` with optional `version`; default current. A reviewer may not read a version below their `firstVersion`: 404. Unknown version: 404. | 119-132 |
| V2 | `title`: the page's present title for the current version, the version's own title for an older one. | 133-136 |
| V3 | Keys: `id, title, code, images, currentVersion, version, owner, canRequestRevision`, and `readerState` (the **caller's** values) only for the current version. | 134-144 |
| V4 | `canRequestRevision`: the owner's account is not deactivated, the page has a bot, the bot is not archived and is in the page's space, and the owner is a member of that space. | packages/db/src/pages/page-collaboration.ts:65-89 |
| I1 | `image`: `version` is required, the `firstVersion` rule holds, the id must be shown by that version (PAG-2 K3). Answer `{src}`. | 160-176 |
| W1 | `saveState` (owner or reviewer): `values` is an object with at most 100 keys `^(?!__proto__$)[A-Za-z0-9_.:-]{1,64}$`, plain JSON at most 6 levels deep, at most 65,536 bytes as compact JSON. Otherwise the generic validation answer. | 148-158; packages/contracts/src/artifacts/page-reader-state.ts:3-34 |
| W2 | Saving merges: named keys move to the end with the new value, others stay in order; while there are over 100 keys or over 65,536 bytes, the oldest keys that this call did not name are dropped. | packages/db/src/pages/page-reader-state.ts:53-67 |
| W3 | A merge that still does not fit: 400 `BAD_REQUEST`, code `PAGE_STATE_LIMIT`, message "A page saves at most 100 values for each reader", "Saved page values must be plain JSON" or "A page saves at most 64 KB for each reader", in this order of checks. | page-reader-state.ts:21-26, 92-95; contracts 24-34 |
| W4 | Values equal to the stored ones write nothing, so `updatedAt` stays. An unreadable row is replaced by the new values. Otherwise `updatedAt` = now. | page-reader-state.ts:75-110 |
| W5 | `{ok: true}`. No signal follows. | 154-157 |
| N1 | `grants` (owner only): `[]` unless `visibility` is `people`; `{id, email}` by address ascending. It never tells whether an address belongs to an account. | 178-194 |
| N2 | `grant` (owner only): `email` is an address of at most 254 characters, stored in lower case. Not on `people`: 409 `CONFLICT` "Choose Specific people before adding someone". | 196-208; packages/contracts/src/artifacts/artifacts-rpc.ts:170 |
| N3 | A new address with 50 grants on the page: 409 `CONFLICT` "This page has reached its sharing limit". An address already there passes. | 210-212 |
| N4 | Binding: look for verified accounts with this address ignoring case, at most 2. Exactly one, and not the caller → its id. None, two or the caller → `userId` null. | 214-226 |
| N5 | A grant that is bound and still has its user keeps `userId` and `firstVersion`. Otherwise `firstVersion` = current version, `bound` = it was bound before or has a user now. | 221-231 |
| N6 | A grant that was bound, lost its user and gets a new one: its open requests are cancelled first (PAG-2 V8 form). | 232-233 |
| N7 | Answer `{id, email}` in all cases; adding the same address twice gives the same id. Signal kind `pages` to the caller and the bound user. | 234-245 |
| N8 | `revoke` (owner only): cancel the grant's open requests, delete it, `{ok: true}` also for an unknown grant id. Signal the caller and the former user. | 248-269 |
| C1 | `comments`: newest first (`createdAt`, `id` descending), 40 a page, only comments on versions from the reviewer's `firstVersion`. Everyone with access sees the comments of all. | 271-298 |
| C2 | `cursor` = a comment id; one that is not visible to the caller under C1: 404. `nextCursor` = last id returned when there are more. | 278-295, 354 |
| C3 | Item: `id, author` (name or null), `mine, version, section, sectionOccurrence` (absent when null), `body, createdAt, resolvedAt, revision`. | 329-352 |
| C4 | `revision` = the newest request of the comment, or null: `{id, status, resultVersion}`. `pending` or `ready` under a grant that is gone or whose account is not verified → `cancelled`; else `pending` older than 30 minutes → `failed`; else the stored status. | 309-352; packages/db/src/pages/page-collaboration.ts:11-13 |
| C5 | `comment` id = lower-case hex SHA-256 of the JSON text `["<pageId>","<userId>","<submissionId>"]` without spaces. | 384-386 |
| C6 | The same submission again with equal `version`, `section`, `sectionOccurrence`, `body` → the same `{id}`, no signal. Different content: 409 `CONFLICT` "This review comment was already posted". This comes before C7 and C8. | 388-401 |
| C7 | `version` must be the current one: otherwise 409 `CONFLICT` "The page has a newer revision". | 359-363, 402 |
| C8 | A reviewer, not the owner, with 30 comments on this page in the last hour: 429 `TOO_MANY_REQUESTS` "You've posted too many comments on this page. Try again later." | 403-416 |
| C9 | Input: `submissionId` UUID, `section` trimmed 1 to 200, `sectionOccurrence?` 0 to 79, `body` trimmed 1 to 4,000. | packages/contracts/src/artifacts/page-collaboration.ts:6-11; artifacts-rpc.ts:177-187 |
| C10 | `resolve`: the owner any comment, a reviewer only their own, both under the `firstVersion` rule; otherwise 404. Same state as asked: nothing changes, `{ok: true}`. | 426-440 |
| C11 | Resolving sets `resolvedAt` = now and cancels the comment's `pending` and `ready` requests with empty drafts. Reopening sets null and leaves requests alone. | 441-450 |
| C12 | `comment` (new one only) and `resolve` (always) signal the page (PAG-1 G1). | 422, 452 |

## Access

| Procedure | Owner | Reviewer | Anyone else |
|---|---|---|---|
| `list` | own grants only | yes | empty list |
| `get`, `image`, `comments`, `comment`, `saveState` | yes | yes, from `firstVersion` (`saveState`: no version rule) | 404 |
| `resolve` | any comment | own comment | 404 |
| `grants`, `grant`, `revoke` | yes | 404 | 404 |

The caller must pass the normal session check and be an active member of the space the session works in. After that, the page's space is **not** the caller's space: run these with `begin_system` and put A1 and A2 into the SQL.

## Transactions and order

1. Reads: one REPEATABLE READ, read-only transaction that starts with the access query (74-86). File bytes are read after it.
2. Writes: access query → `SELECT id FROM pages WHERE id = $1 FOR UPDATE` → **access query again** → work → commit (88-102). The second check sees a visibility change or a revoke that held the lock.
3. The unique keys never decide the result: the page lock orders concurrent grants, comments and saves.
4. Signals after the commit.

## Build steps

1. `review.rs`: `pub struct Access { page: ReviewPage, owner: bool, grant: Option<(String, i32)> }`; `pub async fn access(tx, caller: (&str space, &str user), page_id, owner_only) -> Result<Access, PageError>` as one SQL statement; `begin_read`, `begin_write` that implement the order above; `list`, `get`, `image`, `save_state`, `can_request_revision(tx, &ReviewPage)` (PAG-8 uses `access`, `begin_write`, `can_request_revision`).
2. `grants.rs`: `list`, `add`, `revoke`, `cancel_requests(tx, grant_ids)`; move PAG-2's copy of the cancel statement here if it has one.
3. `comments.rs`: `page(…)`, `add(…)`, `resolve(…)`. Check: unit test for the id of C5 with a fixed example computed by hand from the JSON text.
4. Handlers: the code `PAGE_STATE_LIMIT` goes out as the error's code field, as the shared error type does for other named codes.

## Acceptance tests

Fixture: owner in space A, reviewer who is a member of space B only, a second reviewer, both with verified addresses.

1. Grant by address in mixed case: stored lower case, answer without account data; the reviewer sees the page in `list`, the owner does not see it in theirs. After `restart()` too. (L1, N2, N7)
2. 41 granted pages: two pages of `list`. (L1)
3. Version 1 and 2 exist when the grant is made at current version 2: the reviewer reads 2, gets 404 for 1; comments on version 1 are hidden from them and shown to the owner. (V1, C1)
4. Old version title, `readerState` per caller and only on the current version. (V2, V3)
5. `canRequestRevision` false for: no bot, archived bot, owner no longer a member, deactivated owner. (V4)
6. Grants: not on `people` (exact text), 50 + 1, existing address at 50, two accounts with one address, the owner's own address, an unverified account: `userId` null and an unchanged answer. (N2-N5)
7. Bound account deleted (delete its `"user"` row; `userId` is then null and `bound` still true), address granted again for a new account: `firstVersion` = current version, the old open request is cancelled. (N5, N6)
8. Revoke: the reviewer gets 404 at once, their open request is cancelled; unknown grant id gives `{ok: true}`. A write that waits on the page lock during a revoke ends in 404. (N8, order 2)
9. Comment: new, replay, replay with other text, stale version, 30 + 1 in an hour for the reviewer and not for the owner; the replay of an old submission still answers after the version moved on. (C5-C8)
10. Two concurrent equal submissions: one row, both answers the same id. (C6)
11. Comment list: 41 comments, two with equal `createdAt`; foreign cursor 404; every form of `revision` in C4, with a `pending` request 31 minutes old. (C1-C4)
12. Resolve by owner, by author, by the other reviewer (404); requests cancelled; reopen. (C10, C11)
13. `saveState`: merge order, dropping the oldest at 101 keys, a 64 KB value, depth 7, `__proto__`, equal values keep `updatedAt`, an unreadable row is replaced, `PAGE_STATE_LIMIT`. (W1-W4)
14. Visibility set to `private` by SQL: the reviewer is refused on all ten; a deactivated reviewer, an unverified reviewer, an outsider, a signed-out caller: refused, rows unchanged. (A1-A4)
15. `PgListener`: who is signalled after grant, revoke, comment, replay, resolve. (N7, N8, C12)

## Traps

- `bound` and `userId` are two facts. `bound = true, userId = null` means "had an account once": it must not bind again by itself, only through a new `grant`.
- The size limit counts bytes of `JSON.stringify` (compact, non-ASCII characters unescaped). `serde_json` writes `1.0` where JavaScript writes `1`; normalise numbers without a fraction before counting and storing.
- `saveState` compares decoded values, not text: key order inside a value does not count as a change.
- The comment id is computed with the caller's user id, so two people can send the same `submissionId`.

## Open points

- TS checks an address with Zod's `z.email()`. Use the shared address check of the API if T2 or the organisation area has one; otherwise `is_plausible_email` (`rpc_pages2.rs:431`) and report the difference.
