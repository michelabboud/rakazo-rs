# PAG-8 · A comment becomes a new page version: ask, draft, publish, job `page.revise`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-3 (`access`, `begin_write`, `can_request_revision`), PAG-5 (`check_page`, guide), MTG-1 (`rakazo_db::leases`), MOD-1 (the trait `AskModel` and its types; enough to build with a fake), MOD-13 (the real one; before the procedure is connected), ACC-7 (`ai_data_consents`, recipient of a model) |
| Grade | **C** (one person's text goes to a model on another person's account; consent across spaces) |
| Size | 3 procedures, 1 job; about 1,050 new lines without tests |
| Files you may create or edit | create `crates/db/src/pages/revisions.rs`, `crates/adapters/src/page_revision.rs`, `bins/api/src/pages_pg/revisions.rs`, `bins/worker/src/page_revision.rs`, `bins/api/tests/pg_page_revisions.rs`, `bins/worker/tests/pg_page_revise.rs`; edit `crates/db/src/pages/mod.rs`, `bins/api/src/pages_pg/mod.rs` (three arms) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod page_revision;` · `bins/worker/src/lib.rs`: `pub mod page_revision;` · the worker's handler registration: `page.revise` · `pg_procedures.rs`: `pageReviews/askRevision`, `draft`, `publish` |

**Before the run**, Ari or Opus writes cases 1 to 12 of the API tests and 1 to 12 of the worker tests. Deep review after the run.

## Scope

`/rpc/pageReviews/{askRevision, draft, publish}` and the job `page.revise`: the page's bot model rewrites one page from one comment, without tools and without a conversation; the owner looks at the draft and publishes it.

Not in it: comments and people (PAG-3); the consent question itself (ACC-7); saving pages from a chat (PAG-14).

## Today in Rust

- Memory only: `bins/api/src/rpc_pages2.rs` (search `ask_revision`). No job handler `page.revise` in `bins/worker`.
- `crates/db/src/queue.rs`: `Job`, `ENQUEUE_JOB_SQL`, `CANCEL_JOB_SQL`; `bins/worker/src/…` `HandlerRegistry::register`, `HandlerOutcome::{Ack, Retry, Deferred}`.
- `crates/adapters/src/models/ask.rs` (MOD-1): `AskModel`, `AskScope`, `BotModel`, `Ask`, `AskError`. Never call the runtime directly. `rakazo_core::secret_values` (TOOL-1).

## Tables

- `page_revision_requests`: `id, commentId, retryOf` null, `requesterId, consentSpaceId` null, `grantId` null, `status, createdAt, draftSource` null, `draftCode` null, `resultVersion` null. `retryOf` alone is unique (`page_revision_requests_retryOf_key`) and no foreign key. `grantId`, `requesterId` and `consentSpaceId` have no foreign key either: a removed grant or account leaves the request, Z1 decides. Page or comment deleted: the request is gone with it, so `open` and `finish` treat a missing row as finished work. Drafts are plain text like `page_versions.source`.
- `page_versions`: as in PAG-2, with `abilities` text[]. `ai_data_consents`: `userId, spaceId, recipientKey, version`.
- `spaces`: the pause and deletion columns that `rakazo_db::tenant` reads.

## Behaviour

`V` = `apps/api/src/content/page-revisions.ts`, `J` = `packages/adapters/src/pages/page-revision.ts`.

### Who may have a request open: `authorized(request)`

| Id | Rule | TS |
|---|---|---|
| Z1 | The comment is not resolved and its version is the page's current one. | J 95-98 |
| Z2 | `can_request_revision` (PAG-3 V4). | J 99 |
| Z3 | Without a grant the requester is the page's owner. With one: the page is on `people`, the grant exists for this page and this requester, the account is verified, and `firstVersion` ≤ the comment's version. | J 100-113 |

### `askRevision {pageId, commentId, retryOf?}`

| Id | Rule | TS |
|---|---|---|
| A1 | First the consent state for this page's model (C1 to C3). Not given: 403 `FORBIDDEN`, message and code `AI_CONSENT_REQUIRED`. No usable page, bot or access: 404. | apps/api/src/routes/pages.ts:66-74; V 31-39 |
| A2 | Then under the page lock: the comment, the owner any, a reviewer only their own, not before their `firstVersion`. Otherwise 404. | V 54-68 |
| A3 | A request exists and no `retryOf` → `{ok:true}`, nothing changes. | V 69-70 |
| A4 | `retryOf` is not the newest request: if some request of the comment already has this `retryOf` → `{ok:true}`; else 409 "The bot request changed". | V 71-78 |
| A5 | Page moved on: 409 "The page has a newer revision". Comment resolved: 409 "Reopen this comment first". Newest is `published`: `{ok:true}`. | V 79-81 |
| A6 | Newest is `pending` or `ready`: not older than 30 minutes (only for `pending`) and authorized → `{ok:true}`. Else it becomes `failed` (too old) or `cancelled`, drafts null, and the work goes on. | V 82-89 |
| A7 | Another open request on this page version: 409 "This revision already has a bot request in progress". Open = its comment has this version and is unresolved, `pending` younger than 30 minutes or `ready`, and without a grant or under a grant whose account is verified. | V 90-113 |
| A8 | Limits in the last 24 hours, per page: the owner's own requests 10; all others together 5: 429 "The daily revision limit has been reached". Then a reviewer's own 3: 429 "You've reached your daily revision limit for this page". | V 26-29, 114-129 |
| A9 | Insert `pending` with `retryOf`, requester, `consentSpaceId` = the caller's present space, `grantId`, `createdAt` = the later of now and the previous request + 1 ms. Then Z1 to Z3 on the new row: not authorized → 404 and nothing is kept. | V 130-142 |
| A10 | The job is added in the same transaction: name `page.revise`, payload `{requestId}`, replace key `page-revision:<id>`, at most 6 attempts. **Rust runs it at once in the worker.** TypeScript starts the model in the API process and uses the job 105 s later as a backup; the outcome is the same. | V 143-149; J 34-48, 254-268 |
| A11 | `{ok: true}`, then the page signal. | V 146-150 |

### `draft`, `publish` `{pageId, requestId}` — owner only

| Id | Rule | TS |
|---|---|---|
| D1 | The request must belong to a comment of this page: otherwise 404. | V 153-165 |
| D2 | Order: newer page → 409 "The page has a newer revision"; not authorized → 404; not `ready` or a draft part missing → 409 "The bot draft isn't ready". | V 168-176 |
| D3 | `draft` answers `{code, images}`; images = the base version's pictures whose names the draft uses. A picture list that cannot be read is an error, not an empty list. | V 177-201; `pageImagesNamedIn`, `pageVersionImages` |
| P1 | `publish` of an already published request answers its stored `{version}` before D2. | V 214 |
| P2 | New version = current + 1 with the draft's source and code, D3's images, `abilities` from the checked source, `title` = the page's title. Page: `currentVersion`, `updatedAt` now. Request: `published`, `resultVersion`, drafts null. Comment: `resolvedAt` now. | V 203-239 |
| P3 | `{version}`, then the page signal. | V 242-243 |

### Consent

| Id | Rule | TS |
|---|---|---|
| C1 | The recipient is the company that gets the text: `BotModel::recipient()` (provider, base address) through ACC-7's `ai_recipient`. The model is opened with `bot_model` and the **page owner** as `user_id`, also in `askRevision`. When it cannot be opened (any `AskError`), `askRevision` answers the generic server error and stores nothing. One function does this for `askRevision`, the job and ACC-7's `status` with `pageId`. No recipient (own machine) → always allowed. | J 82-93 |
| C2 | Its key for this page = hex SHA-256 of the JSON `["page-revision","<pageId>","<recipient key>"]`. So a consent counts for one page only. | J 88-92 |
| C3 | Given = a row with the **requester**, the request's `consentSpaceId`, this key and the present disclosure version. A request without `consentSpaceId` is not allowed when there is a recipient. | J 185-198 |

### The job

| Id | Rule | TS |
|---|---|---|
| J1 | A paused or closing space, the page's or the request's `consentSpaceId`: come back in 10 minutes without using an attempt (`Deferred`). The same when the pause is found later. | packages/adapters/src/runs/wakeups/background-job-handlers.ts:207-229; J 330-336 |
| J2 | Attempts 1 to 3 may call the model, 4 to 6 only write an outcome. The last attempt, when it fails after generating, writes the outcome once more without the model. | J 36-38, 232-245 |
| J3 | All work runs under the lease `page-revision:<id>`, 30 s, for 100 s at most. Held by another → retry. | J 133-140 |
| J4 | Not `pending` any more: done. Older than 30 minutes or not authorized: no model call, only J9. | J 146-156 |
| J5 | First: where credits are sold and the owner has no access to a model (billing plan's check; `bot_model` does not do it): no draft. Then `bot_model(&AskScope { user_id: page owner, space_id: page's space, bot_id })`. | J 157-166, 281-287 |
| J6 | Right before the call, read again: pending, young, authorized, both spaces running, consent given. Otherwise no call. | J 171-200, 288 |
| J7 | One call `ask(scope, &model, Ask { operation_id: "page-revision:<id>:<uuid>", kind: Answer, instructions, prompt, max_output: None, thinking_off: false }, signal)` with the `BotModel` that J6 was checked for. 90 s for J5 to J7 together. Instructions and prompt are the two texts of `page-revision.prompt.ts` **byte for byte**; the prompt is JSON with `source`, `reviewedSection`, `reviewedSectionOccurrence` (stored value + 1, absent when null), `reviewerFeedback`. `ask` stores the usage row itself: do not record it again. An `AskError` of `bot_model` or `ask` ends the attempt with an error and J2 decides; its text goes to the log at most, never into the page. | J 289-313; page-revision.prompt.ts:3-25 |
| J8 | The text is trimmed; one code fence around all of it (```` ``` ````, `tsx` or `jsx`) is removed. Empty, equal to the old source, refused by `check_page`, or containing one of `BotModel::secret_values()` (in source or code) → no draft. | J 314-327 |
| J9 | End: page lock, lease still held, request still `pending`, spaces running; then authorized, with a draft and young → `ready` with both drafts; authorized → `failed`; else `cancelled`. | J 205-225 |
| J10 | The page signal after the commit. A lost signal is logged. | J 226 |

## Access

| | Owner in the page's space | Reviewer (verified, grant) | Others |
|---|---|---|---|
| `askRevision` | any comment | own comment | 404 |
| `draft`, `publish` | yes | 404 | 404 |

The reviewer's request runs on the owner's model. That is why A8 limits it and C3 asks for the requester's own consent.

## Transactions and order

1. `begin_write` of PAG-3: access, page lock, access again, then A2 to A10 in one transaction, the job included.
2. All statements on requests, comments and grants run with the system settings (`begin_system`, PAG-1), in the worker too.
3. The job holds **no** transaction while the model works. J9 is one transaction: page lock → `leases::assert_held` → request.
4. A publish between J6 and J9 makes the request unauthorized (Z1): `cancelled`.

## Build steps

1. `revisions.rs`: `authorized(tx, &Row)`, `ask(...) -> Asked::{Same, Created(id)}`, `draft`, `publish`, `open(id)`, `finish(tx, lease, id, Option<Draft>)`.
2. `page_revision.rs` (adapters): `instructions()`, `prompt(...)`, `unfence(text)`, `recipient_key(page, key)`, with the TS texts as fixtures.
3. The worker's handler: J1 to J10 with `Arc<dyn AskModel>` from the worker's state; tests give a fake that records what it was asked.
4. API handlers with the `Arc<dyn AskModel>` of the API's state. As long as MOD-13 is not in main, `askRevision` answers 503 `SERVICE_UNAVAILABLE` "Page revisions are unavailable".

## Acceptance tests

API (`pg_page_revisions.rs`):
1. Owner and reviewer ask; the row, the job with its key and payload, one signal each. (A9-A11)
2. Reviewer asks for the owner's comment: 404; a comment before `firstVersion`: 404. (A2)
3. Ask again: no second row. `retryOf` right, repeated, and wrong. (A3, A4)
4. Stale version, resolved comment, published request: A5 in this order.
5. `pending` of 31 minutes → `failed` and a new one; an open request of a removed grant → `cancelled`. (A6)
6. Two comments, second asked while the first is open: 409. (A7)
7. Limits: 10 + 1 by the owner; 5 + 1 by others together; 3 + 1 by one reviewer; rows 25 hours old do not count. (A8)
8. Consent missing, for another page, of another person, in another space, of an old disclosure version: refused; no recipient: allowed. (A1, C1-C3)
9. Two equal calls at once: one request, one job.
10. Draft: pictures, every refusal in the order of D2, reviewer 404. (D1-D3)
11. Publish: all rows of P2; twice: same version; two at once: one new version. (P1, P2)
12. Publish after a newer save: 409, draft untouched.

Worker (`pg_page_revise.rs`), with a fake `AskModel` that a test controls:
1. Good answer: `ready`, scope with the page owner, operation id, kind and both texts equal to the fixture; this package writes no usage row. (J7, J9)
2. White space around the answer, fenced answer, same source, empty, invalid page, page with the model key: draft or `failed` as in J8.
3. The comment is resolved, the grant removed, the page republished or the consent removed **while the model is being chosen**: no call. (J6)
4. The same **while the model writes**: `cancelled`, no draft kept. (J9)
5. Page's space paused; requester's space paused; paused in the middle: deferred, attempts unchanged, works after the resume. (J1)
6. `ask` gives `Temporary` three times, and in a second case `bot_model` gives `NoModel`: three attempts with the model, then `failed` without one. (J2, J7)
7. Database error on J9 in attempt 6: one more try without the model. (J2)
8. Two workers on one request: one call. (J3)
9. Lease lost while writing: nothing written. (J9)
10. A request of 31 minutes: no call, `failed`. (J4)
11. Owner without model access: no call, `failed`. (J5)
12. Shutdown in the middle of a call: the next attempt ends it.
13. The page is deleted while the model writes: the job ends without an error and without a row.

## Traps

- The limit of "others together" is counted by `requesterId <> owner`, so a reviewer whose account is gone still counts.
- `createdAt` decides which request is the newest. Two in one millisecond must not be equal: A9.
- The regular expression of J8 needs white space after the fence line and before the closing fence. A fence in the middle of the page stays.
- Neither the comment nor the page text goes to the log.

## Open points

- A model that the server pays for is `Refused` until MOD-13 has the charge observer of BIL-13. Report it when that is still missing at the end of this package.
