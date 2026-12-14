# PAG-4 · Files: upload and download routes, and the same rows as TypeScript

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T6 (`rakazo_db::tenant`), MEM-1 (`space_changes::publish`; it also edits `artifacts_pg.rs`, so run after it) |
| Grade | **B** (versions are numbered under concurrency, files outside the database) |
| Size | 2 HTTP routes, 4 procedures corrected; about 1,100 new lines without tests |
| Files you may create or edit | create `bins/api/src/artifact_routes_pg.rs`, `crates/core/src/attachments.rs`, `bins/api/tests/pg_artifact_routes.rs`; edit `bins/api/src/artifacts_pg.rs`, `bins/api/src/artifact_storage.rs`, `crates/contracts/src/threads_attachments.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod attachments;` · `bins/api/src/lib.rs`: `mod artifact_routes_pg;` · `bins/api/src/app.rs`: merge its router in PostgreSQL mode |

## Scope

`POST /api/artifacts`, `GET /api/artifacts/{artifactId}`; the rules of `artifacts/create`, `listSpace`, `remove` and, for the file not found case, `get` and `getById` that differ from TS today.

Not in it: `artifacts/markUp` (PAG-6), step screenshots and files written by tools (tools area), storage in S3 or Azure (README, "not planned here"), bot exports.

## Today in Rust

- `bins/api/src/artifacts_pg.rs` serves `create` (459), `get`, `getById`, `list`, `listSpace` (647), `listVersions`, `markUp` (791), `remove` (866). `resolve_chat`, `lock_chat`, `lock_membership` and `conversation_visible_sql!` are right: keep them. Wrong: `stage_and_insert` (284) and its advisory key (345), the filter for `madeByBots` (714), the order of removal (886-903), the type and size checks in `create` (526-535).
- `bins/api/src/artifact_storage.rs`: `write_bytes` (80), `read_bytes` (129), `remove_bytes` (165). Local disk only. A missing file becomes a 500 today.
- `crates/auth/src/content_crypto.rs`: `seal_artifact` (500), `open_artifact` (547), `is_sealed_artifact`. The sealed form is cut into segments.
- `crates/contracts/src/threads_attachments.rs`: allowed types, `attachment_max_bytes` (176), the size label (181), `max_count` (191). No type inference, no stored name.
- The origin rules: `bins/api/src/auth_guard.rs` (`TrustedOrigins`, 506) and the session resolver that `/rpc` uses. Read how `/rpc` refuses an untrusted origin and use the same function.

## Tables

`artifacts`: `id, spaceId, botId` null, `groupId` null, `userId, runId` null, `meetingSessionId` null, `memberUserId` null, `name, description` null, `mimeType, size, hash, storageKey, rootArtifactId` null, `version, standalone, clientNonce` null, `createdAt`. Unique: `artifacts_family_version_key` on the expression `(COALESCE("rootArtifactId", id), version)`, `(spaceId, userId, clientNonce)` and `meetingSessionId`. Tell the clashes apart by the constraint's name. `rootArtifactId` is a foreign key with `ON DELETE CASCADE`; `userId` and `runId` have none, a deleted bot sets `botId` to null, a deleted group or meeting deletes its rows. `createdAt` is `timestamp(3)` without a zone. Names and descriptions are plain; the bytes are sealed in storage.

## Behaviour

`A` = `apps/api/src/content/artifacts.ts`, `R` = `apps/api/src/content/artifact-routes.ts`, `C` = `packages/core/src/messages/attachments.ts`.

### Type, name, size

| Id | Rule | TS |
|---|---|---|
| M1 | `infer_mime(name, reported)`, first match wins: `application/x-zip-compressed`, `application/x-zip`, `multipart/x-zip` → `application/zip`; `application/x-rar-compressed`, `application/x-rar`, `application/rar` → `application/vnd.rar`; `application/x-7z` → `application/x-7z-compressed`; `audio/mp3` → `audio/mpeg`; `audio/x-wav`, `audio/wave`, `audio/vnd.wave` → `audio/wav`; `audio/x-m4a` → `audio/mp4`. | C 496-519 |
| M2 | Then by the extension after the last dot, ignoring case: `.md` (markdown) with reported empty or `text/plain` → `text/markdown`; `.csv` with `application/vnd.ms-excel` → `text/csv`. Then an allowed reported type is kept. Then the type of the extension, or none. The extension table is at the cited lines. | C 520-534; the table `EXTENSION_MIME_TYPES` in the same file |
| M3 | For an upload the inferred type is used only when it is an audio or archive type; otherwise the reported type stays. | A 44-53 |
| M4 | The result must be an allowed type: otherwise 400 "Unsupported attachment type: <type>" (the type after M3). | C 103-107 |
| M5 | Stored name: for the three Office types (`.xlsx`, `.docx`, `.pptx`) a name that does not end in the type's extension (ignoring case) loses its own extension (only when the dot is not the first character) and gets the right one; the stem is cut to 255 minus the extension's length in UTF-16 units, never inside a character. Other types keep their name. | C 540-559 |
| M6 | Size limit: `MAX_UPLOAD_SIZE_MB`, a whole number of MiB, default 10. An invalid value stops the start of the API: "MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range". | C 56-72 |
| M7 | Base64 input (`create`): trimmed. Empty → "Attachment content is empty"; longer than `ceil(max/3)*4` → "Attachment exceeds the <n> MiB limit"; length not a multiple of 4 or a foreign character → "Attachment content is not valid base64"; zero bytes → empty message; too many bytes → limit message. All 400. | C 74-101 |
| M8 | `description` trimmed; empty → null. | A 300-369 |

### Saving

| Id | Rule | TS |
|---|---|---|
| S1 | Order: replay check, type (M1-M5), bytes (M7), store the file, then the transaction of S3-S8. When the transaction fails, or finds a replay, the new file is removed. | A 55-136, 261-369 |
| S2 | Replay: a row with the same space, user and `clientNonce`. For a group: same `groupId`, else 404. For a bot: same `botId` and no group, else 404; then `memberUserId` must match the chat's, else 409 "This chat changed. Open it again to send." with the chat-moved code. The replay answers the stored row and writes nothing. | A 396-422 |
| S3 | Inside the transaction the bot row is read `FOR SHARE` (with `botId` set). Its private member must still be the one the request resolved: otherwise the chat-moved answer. | A 300-345, 384-393 |
| S4 | `expectedThreadId` is compared with the chat of the bot or group before anything is stored, and its private member again in the transaction. | A 332-338; R 74 |
| S5 | **A file for a group has `botId` = the group's first member's bot** and `groupId` set. No member → 404. | R 64-76; apps/api/src/routes/content.ts:69-81 |
| S6 | Version lock: `pg_advisory_xact_lock(hashtextextended(P \|\| lower($name), 0))`, P = `spaceId`, `botId`, `groupId` or "", then `memberUserId` when set, then "", joined by U+001F. TS and Rust must take the same lock while both run. | packages/db/src/artifacts/artifact-versions.ts:80-125 |
| S7 | Previous version: same space, bot, group, member, `lower(name)` equal, `standalone` false, type not hidden; highest `version`, then newest. `rootArtifactId` = its root or id, `version` + 1. None → root null, version 1. | artifact-versions.ts:51-68 |
| S8 | A clash on `artifacts_family_version_key`: the whole transaction again, five attempts in total. A clash on the nonce key: the replay of S2. The same repeat when the root was removed between S7 and the insert (foreign key `artifacts_rootArtifactId_fkey`): the next attempt starts a new family. TypeScript answers that last case with an error. | artifact-versions.ts:80-125 |
| S9 | Hidden types, everywhere a person lists, opens or removes files: the MCP app type of `artifact-versions.ts:11` and the four `image/…;profile=step-screenshot` types. | packages/contracts/src/threads/attachments.ts:22-35; A 444-463 |

### `listSpace`, `remove`, `get`

| Id | Rule | TS |
|---|---|---|
| L1 | The whole selection in one statement: rows of the space (and bot) visible to the caller, created at or before `asOf`, not hidden; newest version per family; count per family; then filter, then cursor, then `ORDER BY "createdAt" DESC, id DESC LIMIT take + 1`. `take` 1 to 60, default 30. | A 646-697 |
| L2 | `madeByBots` looks at the newest version only: `runId` or `meetingSessionId` is set. | A 654-657 |
| L3 | Item `id` is the family's root id. `versionCount` counts the visible versions up to `asOf`. | A 703-717 |
| L4 | Cursor `v1.` + base64url of `{"createdAt","id","botId","madeByBots","asOf"}`, `id` = the last row's own id. A missing `madeByBots` reads as false. Another `botId` or `madeByBots` than the request, or anything unreadable: 400 "Invalid artifact cursor". | A 579-668, 718-728 |
| L5 | `remove` finds the family from any version id; unknown or hidden → 404. It removes one version at a time: **first the file, then the row**, children before the root. The root: lock it `FOR UPDATE`, look for a child, go back to the children if one appeared, else file, then row. `{ok: true}`. | A 769-845 |
| L6 | A file that is already gone counts as removed. Any other storage error stops with the row still there, so a repeat can finish. | A 847-874 |
| L7 | `get`, `getById` with a row whose file is missing: 404, not 500. | R 35-36 |

### Routes

| Id | Rule | TS |
|---|---|---|
| H1 | `POST`: a cookie request from an untrusted origin → 403 `{"error":"Request origin is not allowed."}`, before the session is read. No session → 401 `{"error":"Unauthorized"}`. | R 88-94; apps/api/src/http/rpc-route.ts:112-145 |
| H2 | Query: `botId` or `groupId`, exactly one; `mimeType` trimmed; `clientNonce` ≤ 200; `expectedThreadId`. Header `x-rakazo-file-name` percent-decoded and trimmed, 1 to 255; undecodable = empty. `content-type` exactly `application/octet-stream`; a body. Any U+0000. One failure → 400 `{"error":"Invalid attachment upload."}`. | R 24-30, 79-111 |
| H3 | `content-length` above the limit → 413 `{"error":"Attachment exceeds the <n> MiB limit"}`. A body that grows over it while being read → 400 with the same text; zero bytes → 400 "Attachment content is empty". | R 112-116; A 84-136 |
| H4 | 200 with the fields of `artifacts/create` and `cache-control: no-store`. Signal kind `artifacts` to the space, here only: the procedure `create` sends none. | R 117-130; A 424-437 |
| H5 | `GET`: a cookie request with `sec-fetch-site: cross-site` or `same-site` and no trusted origin → 403 as H1. Target rule as H2, else 400 `{"error":"Invalid artifact request."}`. The row must belong to the named bot (no group) or group. | R 138-155; A 444-463 |
| H6 | ETag = `"<hash, or id when empty>"`. `if-none-match`: `*`, weak tags and lists count → 304 without body. | A 503-505; apps/api/src/http/conditional-request.ts:2-8 |
| H7 | Headers of 200 and 304: `cache-control: private, no-cache`, `vary: Cookie, Authorization`, `x-content-type-options: nosniff`, `etag`. 200 also: `content-type` = stored type, `content-disposition: attachment`, `content-security-policy: default-src 'none'; sandbox`. | R 156-188 |
| H8 | The first piece is read and opened before the answer starts, so a missing or unreadable file gives a real status. | R 163-167 |
| H9 | Errors: database outage → the API's 503 answer; not found or file missing → 404 `{"error":"Not found"}`; validation → 400 with its text; a refusal with a known kind → its status and text; a caller that went away → nothing sent; else 500 `{"error":"Attachment upload failed."}` or `"Attachment download failed."` and one log line without the file name. | R 32-46 |

## Access

| Caller | Upload and download |
|---|---|
| Member of the space; bot's or group's chat visible to them | yes |
| Member; private chat of someone else, or that chat's file | 404 |
| Other space, unknown id, hidden type | 404 |
| No session | 401 |

Both cookie sessions and bearer tokens count, as for `/rpc`.

## Transactions and order

1. No database transaction is open while bytes move. Upload: check chat → receive to a temporary sealed file → `rename` to its final name → transaction S3-S8 → answer.
2. Lock order: membership, bot `FOR SHARE`, advisory version key, insert. Removal takes only the root row.
3. A crash between file and row leaves a file without a row; TS accepts this as well. Do not add a sweep.

## Build steps

1. `crates/core/src/attachments.rs`: `infer_mime`, `upload_mime`, `stored_name`, `decode_base64`, `upload_limit_from_env`. Port every case of `packages/core/src/messages/attachments.test.ts` for these functions.
2. `artifact_storage.rs`: `write_stream(pool, ring, space, key, stream, limit) -> Written { size, hash }` sealing segment by segment, `open_stream(...)`, `NotFound` as its own error. Byte format unchanged: a file written by `seal_artifact` opens with `open_stream` and the reverse.
3. `artifacts_pg.rs`: S1-S9 in `stage_and_insert`, L1-L7.
4. `artifact_routes_pg.rs`.

## Acceptance tests

1. Upload by route, restart, download: same bytes, headers of H7, file on disk is not the plain text. (H4, H7, H8)
2. 304 for `*`, a weak tag, a list; 200 for another tag. (H6)
3. Every 400, 401, 403, 413 of H1-H5 with its exact body, and no row and no file afterwards.
4. A chunked body without length that passes the limit: 400, no file left. (H3)
5. `clip.mp3` as `audio/mp3`, `data.csv` as Excel type by route (stays `application/vnd.ms-excel`, M3), `a.zip` as `application/x-zip`, `x.exe` refused with its text. (M1-M4)
6. `Invoice.docm` sent as the Word type is stored as `Invoice.docx`; a name of 255 characters; `.docx` alone. (M5)
7. Base64 messages of M7 in order.
8. Two uploads `Plan.md` and `plan.MD` at the same time, 20 rounds: versions 1 and 2, one root. With a second connection that holds the TS lock key the insert waits. (S6-S8)
9. Replay: same nonce gives the same row and leaves one file; another bot 404; private chat switched → chat-moved. (S1-S4)
10. Group upload: `botId` is the first member's bot. (S5)
11. `listSpace`: 31 families, a new version between two pages does not move entries, deleted cursor row, `madeByBots` by `meetingSessionId`, foreign cursor refused. (L1-L4)
12. `remove`: three versions; storage error on the second leaves it and the root; repeat finishes. Upload of a new version during removal, also after the root's lock was taken: no row without a file, and the upload ends as version 1 of a new family. (L5, L6)
13. Row whose file is missing: 404 in `get`, `getById` and by route. (L7)
14. Private member's file: the other member and another space get 404 on every path; signed out 401.
15. `PgListener`: one `artifacts` signal after the route upload, none after a failed one. (H4)

## Traps

- `length` limits in TS count UTF-16 units. The database `lower()` and Rust `to_lowercase()` differ for some letters: use SQL `lower()` in S6 and S7.
- Rows that Rust has written for groups have `botId` null. Reads must still show them; do not rewrite them.
- Deleting the root row would delete its versions too and leave their files behind. L5 removes children first and looks again under the root's lock; never rely on the cascade here.
- `object:` storage keys belong to object storage. With local disk they are a missing file (404). Never build a path from one.

## Open points

- The body limit of the API's router: the upload route needs its own, equal to M6. Find where the general limit is set before step 4.
