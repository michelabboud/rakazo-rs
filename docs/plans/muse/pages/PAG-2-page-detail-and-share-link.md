# PAG-2 · One page in full, its visibility, and the public share link

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1 |
| Grade | **C** (link token, sealed secret, public route) |
| Size | 2 procedures, 2 web routes; about 900 new lines without tests |
| Files you may create or edit | create `crates/db/src/pages/detail.rs`, `crates/db/src/pages/sharing.rs`, `crates/db/src/pages/images.rs`, `crates/db/src/pages/reader_state.rs`, `bins/api/src/pages_pg/detail.rs`, `bins/api/src/pages_pg/shared_routes.rs`, `bins/api/src/window_counter.rs`, `bins/api/tests/pg_page_sharing.rs`; edit `crates/db/src/pages/mod.rs`, `bins/api/src/pages_pg/mod.rs` (two `match` arms, one merge) and `crates/db/src/pages/library.rs` (only: `remove` calls `forget_share_secret`) |
| Shared lines | `bins/api/src/lib.rs`: `mod window_counter;` · `bins/api/src/app.rs`: merge `pages_pg::shared_routes::router(…)` **outside** the product-session layer · `bins/api/src/auth_guard.rs` `session_exemption`: the two public paths, if that function must know them · `pg_procedures.rs`: `pages/get`, `pages/setVisibility` |

**Before the run**, Ari or Opus writes `bins/api/tests/pg_page_sharing_acceptance.rs` with cases 1 to 12 below. Deep review after the run.

## Scope

`/rpc/pages/get`, `/rpc/pages/setVisibility`, `GET /api/v1/pages/shared/:token`, `GET /api/v1/pages/shared/:token/images/:imageId`. Also two shared pieces that later packages use: reading a stored page picture (`images.rs`) and reading and fitting reader state (`reader_state.rs`), and the fixed-window request counter.

Not in it: granting and revoking people (PAG-3), page apps (PAG-9), creating pictures (PAG-14), the web page `/p/<slug>-<token>` itself (front end).

## Today in Rust

- Memory only: `bins/api/src/rpc_pages2.rs` `detail_of` (1270), `share_url_for` (1259), `page_share_url` (337), `review_url` (358), `validate_page_state` (586), `page_state_value_ok` (572), `fit_page_state` (616). No `/api/v1/pages/shared` route exists.
- Sealing one secret: `rakazo_auth::secret_seal::{seal_secret (58), open_secret (84)}` with the raw `ENCRYPTION_KEY` and the secret's id as record id. `bins/api/src/rpc_bots2.rs:2821-2850` shows the insert of a `secrets` row.
- Contract types: `PageDetail` (942), `PageGetInput` (1328), `PageSetVisibilityInput` (1345), `PageSetVisibilityOutput` (1352), `PageImageSource` (1500) in `crates/contracts/src/artifacts.rs`. A type for the shared page is missing: add it in `detail.rs` as a private serialize struct.
- Caller address: `crate::client_ip::ClientIp` (request extension).

## Tables

- `pages` as in PAG-1. `shareTokenHash` = lower-case hex SHA-256 of the token text. `shareSecretId` names a `secrets` row.
- `secrets`: `id, userId, organizationId` null, `spaceId, kind, ciphertext, createdAt`. Link tokens have kind `page_share`, `userId` = owner, `spaceId` = the page's space; `ciphertext` is the sealed token, record id = the row's id. `organizationId` stays null (check `secrets_owner_check`). `pages.shareSecretId` is a foreign key: a deleted secret sets it to null, so insert the new secret before the page names it.
- `page_versions`: `id, pageId, version, title, source, code` text; `images` jsonb null: an object of picture name → `page_images.id`; `abilities` text array; unique `(pageId, version)`. `source` and `code` are plain text.
- `page_images`: `id, pageId, spaceId, hash, mimeType, width, height, size, storageKey`; unique `(pageId, hash)`. The bytes are in artifact storage under `spaceId` and `storageKey`, sealed as every artifact.
- `page_reader_states`: `id, pageId, userId, spaceId, values` jsonb, `updatedAt`; unique `(pageId, userId)`. `values` is an **array of `[key, value]` pairs**, oldest first, not an object. `updatedAt` has no default: always write it. Only the system settings see this table (PAG-1, Tables).

## Behaviour

Lines are in `/home/michel/projects/rakazo/apps/api/src/content/pages.ts` unless another file is named.

| Id | Rule | TS |
|---|---|---|
| G1 | `get` input is strict: `pageId`, `version?` (whole number from 1), `link?`. Without `version` the current one. A version that does not exist answers like an unknown page. | 220-238; packages/contracts/src/artifacts/artifacts-rpc.ts:225-232 |
| G2 | Answer = summary (PAG-1 S1) + `version, code, images, abilities, owner {name, image}, shareUrl`, and `readerState` only when the version shown is the current one. `source` is never in an answer. | 239-260 |
| G3 | `abilities`: only the known ones, always in the order `ask`, `notify`. | packages/contracts/src/artifacts/page-abilities.ts:7, 17-19 |
| G4 | `images`: the stored object when it has at most 24 entries with names `^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$` and id values; `null` gives `{}`; a stored value that does not match is logged and answered as `{}`. | packages/db/src/pages/page-images.ts:6-20; packages/contracts/src/artifacts/pages.ts:25-32 |
| G5 | `shareUrl` is null unless `link: true`. Then: visibility `people` → `<web origin>/review/<encoded id>`; `link` with a secret → the share URL (U1); else null. A token that cannot be opened is logged and gives null; the call succeeds. | 200-213, 246-252; packages/contracts/src/artifacts/page-collaboration.ts:49 |
| G6 | Only with `link: true`, whatever the visibility: `printUrl` = `<web origin>/page/<id>/print?space=<space id>` and `appUrl` = `<web origin>/page/<id>?space=<space id>`, both parts percent-encoded. Without it the two keys are absent. | 253-258; packages/contracts/src/artifacts/page-apps.ts:41-59 |
| G7 | `readerState` is the owner's saved values as an object; `{}` when there is no row or the row does not match the stored shape (logged). | 232-236, 259; packages/db/src/pages/page-reader-state.ts:32-51 |
| U1 | Share URL: `<web origin>/p/<slug>-<token>`; slug = title in Unicode NFKD, lower case, every run outside `a-z0-9` → `-`, leading and trailing `-` removed, cut to 60, trailing `-` removed again; an empty slug gives `/p/<token>`. | packages/contracts/src/artifacts/pages.ts:118-127 |
| V1 | `setVisibility` input is strict: `pageId`, `visibility` one of `private`, `people`, `link`. | artifacts-rpc.ts:241-245 |
| V2 | To `private` or `people`: `visibility` set, `shareTokenHash` and `shareSecretId` null, the old secret row deleted. Answer `{visibility, shareUrl}` with the review URL for `people`, null for `private`. | 442-457 |
| V3 | To `link` when the page is on `link` and its token opens: nothing is written, the same URL is returned, no signal. | 458-467 |
| V4 | To `link` otherwise: a new token of 32 system-random bytes, base64url without padding (43 characters). Its hash, its sealed secret row and `visibility = 'link'` are written together. | 468-497 |
| V5 | If a concurrent call has put a live link there meanwhile, that link is kept and returned; the new token is dropped. If the winner's link cannot be read either: CONFLICT (V7). | 386-388, 502-509 |
| V6 | A link whose token cannot be opened is replaced: the swap allows exactly that old `shareSecretId`. | 462-465, 386 |
| V7 | The write is conditional on `shareSecretId` and `visibility` as read. If it hits no row the whole transaction is undone and tried once more; the second time: 409 `CONFLICT` "The page's sharing changed at the same time; try again". | 354-358, 378-427 |
| V8 | Leaving `people` (to `private` or `link`): in the same transaction every open revision request of the page's grants is cancelled (status `pending` or `ready` → `cancelled`, `draftSource` and `draftCode` null), then all grants are deleted. `people` → `people` keeps them. | 402-412; packages/db/src/pages/page-collaboration.ts:105-111 |
| V9 | `updatedAt` does not change. | 390-399 |
| V10 | After the commit: signal kind `pages` to the owner and to each former grantee with a user id, also for `people` → `people`. | 451, 511 |
| K1 | Shared read: the token must be exactly 43 characters of `A-Z a-z 0-9 _ -`; look up by hash; `visibility` must be `link` and `shareSecretId` not null; the current version must exist. Anything else: 404 `{"error":"Not found"}`, one answer for every reason. | 551-577; pages.ts (contracts) 130-133 |
| K2 | Answer 200: `title` (the page's present one), `code`, `images`, `version`, `updatedAt`. No id, owner, bot or space. | 579-593 |
| K3 | Image: the id must be one of the values in the current version's `images`, and a `page_images` row of this page. Answer `{"src": "data:<mime>;base64,<bytes>"}`. Otherwise the same 404. Here a stored `images` value that does not match its shape is an error, not `{}`. | 595-606; packages/db/src/pages/page-images.ts:25-40 |
| K4 | Limits per caller address and minute: 120 page reads, 480 image reads, counted apart. Over it: 429 `{"error":"Too many requests"}`, `retry-after: 60`. The count happens before the lookup. | apps/api/src/content/shared-pages.ts:8-10, 29-44 |
| K5 | Every answer of both routes, errors too: `cache-control: no-store`, `x-robots-tag: noindex, nofollow`, `referrer-policy: no-referrer`. | shared-pages.ts:12-16 |
| W1 | Request counter: fixed window per key from its first request; expired windows are dropped; at most 10,000 keys, then keys share a coarser one (IPv6 /48, IPv4 /24), and at 10,000 coarse keys one overflow key. An IPv6 address counts as its /64, a missing address as `unknown`. | apps/api/src/http/window-counter.ts:3-62 |

## Access

- `get`, `setVisibility`: the page's owner only, as in PAG-1. A grantee uses `pageReviews/get`.
- The two shared routes need no session and take no space from the caller. They read with the system settings (`begin_system`, PAG-1) and nothing but the rows of K1 to K3. File bytes are read from the **page's** space. They run no tool, no model and write nothing.

## Transactions and order

1. `get`: one transaction for page, version, owner and state; the state after `enter_system`. `open_secret` after the commit.
2. `setVisibility` to `link`: read the page (owner condition) → try the present link → create and seal the token → transaction: `pages` row read again with the owner condition → V5 check → insert `secrets` → conditional `UPDATE pages` → `enter_system` → V8 → delete the old `secrets` row → commit → signals. The page is locked with `FOR UPDATE` at the first read inside the transaction, so it follows PAG-3 and PAG-8. With the lock, V7 can only happen when the page was deleted: answer 404 then; keep the conditional update as the second guard.
3. A failed swap leaves no `secrets` row, because the insert is in the same transaction.

## Build steps

1. `bins/api/src/window_counter.rs`: `pub(crate) struct WindowCounter`, `fn new(window: Duration)`, `fn count(&self, key: &str) -> u32`, `pub(crate) fn throttle_key(ip: Option<IpAddr>) -> String`. Monotonic clock. Unit tests for W1.
2. `reader_state.rs`: `read(tx, page_id, user_id) -> PageStateEntries`, `fit(saved, values)`, `save(tx, page_id, space_id, user_id, values) -> Result<(), StateError>` (used by PAG-3, PAG-9, PAG-14). Move no code out of `rpc_pages2.rs`; write it against the entries form.
3. `images.rs`: `version_images(value, strict: bool)`, `names_in_source(source) -> BTreeSet<String>` (pattern `(?<![\w-])image:([A-Za-z0-9][A-Za-z0-9_.-]{0,63})`, page-images.ts:57-66), `find_for_version(tx, page_id, images, image_id) -> Option<StoredPageImage>`.
4. `sharing.rs`: `set_visibility(tenant, page_id, change: ShareChange) -> ShareOutcome { Kept, Changed { users } }`; `forget_share_secret`; `shared_version(tx, token_hash)`.
5. Handlers and the public router. `percent-encode` as `encodeURIComponent` does.
6. The web origin comes from the configuration value the rest of the API uses for links; do not read a new variable.

## Acceptance tests

1. `get` of the current version: every key of G2 and no other; `readerState` present. An old version: its own `code` and `images`, no `readerState`. Unknown version: 404. Same after `restart()`. (G1-G4, G7)
2. `link: true` for private, people, link: the three `shareUrl` forms, both extra URLs; without `link` none of them. (G5, G6)
3. Stored `images` and `values` of a wrong shape: `get` succeeds with `{}`. (G4, G7)
4. Turn the link on: the URL ends in 43 characters; the database holds a hash and a sealed value, and no column holds the token; the shared route opens it. Turn on again: same URL, no new `secrets` row. (V3, V4, K1, K2)
5. Off and on again: a different URL; the old one answers 404; exactly one `secrets` row remains. (V2)
6. Two concurrent turn-ons: both answers carry the same URL, one `secrets` row. (V5)
7. A `ciphertext` that cannot be opened: `get` gives `shareUrl: null`; turning on replaces it. (V6, G5)
8. `people` with two grants and one `ready` request → `private`: grants gone, request `cancelled` with empty drafts; a `PgListener` sees the owner and both former grantees. `people` → `people`: grants stay. (V8, V10)
9. `updatedAt` is unchanged through all of this. (V9)
10. Shared route: 42 and 44 characters, a foreign character, an unknown token, a private page, a page whose `secrets` row was deleted (the foreign key sets `shareSecretId` to null): one identical 404 with the three headers. (K1, K5)
11. Shared image: shown by the current version → data URL; an image of an older version only, of another page, a random id → 404. (K3)
12. 121st page read and 481st image read of one address in a minute → 429 with `retry-after`; another address still reads; two IPv6 addresses of one /64 share a window. (K4, W1)
13. Another member, a grantee, the other space, a former member and a signed-out caller on both procedures: refused, rows unchanged.
14. Titles for U1: "Crème brûlée — 2026!", only punctuation, 80 letters, a cut that ends in `-`.

## Traps

- The slug uses NFKD: "é" becomes "e" plus a mark, and the mark becomes a dash, so "Crème" gives `cre-me`. `page_share_url` in `rpc_pages2.rs` skips this step and cuts the title before it builds the slug; do not reuse it. If no NFKD function is in the workspace, a table for the compositions of Latin letters is **not** enough: stop and report. (`grep unicode-normalization Cargo.lock` first; using a crate that is already locked as a path dependency still needs a line in `Cargo.toml`: report that too.)
- A page on `link` whose secret row is gone is closed for readers (K1), and the owner's next turn-on makes a new link.
- `code` can be up to a few hundred KB: do not log it.
- The public router must not sit behind the session layer, and must not inherit a cookie check.

## Open points

- TS talks to a secret store that may be remote (`secrets.put`, `secrets.delete`). Rust writes local sealed rows. If no `ENCRYPTION_KEY` is configured, answer 503 `SERVICE_UNAVAILABLE` and write nothing; never store the token in plain text. Compare with what the saved-keys area decides.
