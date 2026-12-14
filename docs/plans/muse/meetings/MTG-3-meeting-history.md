# MTG-3 · Past meetings and their transcripts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (space signal), the example area |
| Grade | **B** (private, sealed content) |
| Size | 4 procedures, 1 extension of the artifact reader; about 900 new lines |
| Files you may create or edit | create `crates/db/src/meetings.rs`, `crates/core/src/meeting_transcript.rs`, `bins/api/src/rpc_meetings_pg.rs`, `bins/api/tests/pg_meeting_history.rs`; edit `bins/api/src/artifacts_pg.rs` (only where an artifact's bytes are read) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod meetings;` · `crates/core/src/lib.rs`: `pub mod meeting_transcript;` · `bins/api/src/lib.rs`: `mod rpc_meetings_pg;` · `app.rs`: pool and key ring for the mount below · `pg_procedures.rs`: `meetings/list`, `meetings/transcript`, `meetings/shareTranscript`, `meetings/deleteTranscript` |
| Mount | The four paths are in `bins/api/src/rpc_meetings2.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**S** = `packages/adapters/src/meetings/meeting-service.ts`, **T** = `packages/adapters/src/meetings/meeting-transcript.ts`, **K** = `packages/contracts/src/meetings/meetings.ts`, **R** = `apps/api/src/meetings/meeting-routes.ts`, **V** = `packages/adapters/src/meetings/meeting-provider.ts`.

## Scope

`meetings/list`, `meetings/transcript`, `meetings/shareTranscript`, `meetings/deleteTranscript`; the repository for `meeting_sessions` that MTG-5, 6 and 8 build on; reading the bytes of a shared transcript as an artifact.

Not in it: provider calls (MTG-4), `join`, `leave`, the webhook and the job (MTG-5), `ask` and the bot tool (MTG-6), upcoming meetings (MTG-9).

## Today in Rust

`bins/api/src/rpc_meetings2.rs` answers from `Meetings2Store`. Contract types: `rakazo_contracts::meetings::{MeetingBotInput, MeetingSessionInput, MeetingsListOutput, MeetingSummary, MeetingTranscriptOutput, MeetingTurn, MeetingAttendance, MeetingStatus, MeetingPlatform, has_left_meeting}`. Sealing: `rakazo_auth::content_crypto::{seal_text, open_text, ContentLocation}`, `rakazo_db::content_read::open_text`, `rakazo_db::space_keys`.

## Tables

- `meeting_sessions`: `id, spaceId, botId, userId, provider, platform, status` text; `meetingUrl, transcript, attendees` text null, **sealed** (table `meeting_sessions`, owner = `userId`, `packages/db/src/encryption/content-encryption.ts:100-109`, `content-keys.ts:205`); `activeKey` text null unique; `externalId, recordingId, transcriptId, error` text null; `shareTranscript` bool; `requestedAt, receivedAt, closedAt, scheduledFor` null; `expiresAt, createdAt`. Unique `(provider, externalId)`. Deleting the space, the bot or the user deletes the row (`schema.prisma:3892-3927`).
- `artifacts`: `id, spaceId, userId, botId, name, mimeType, size, hash, storageKey, standalone, meetingSessionId` (unique), defaults for the rest. Deleting the session deletes the artifact too (foreign key with cascade, `schema.prisma:2663`).
- `bots`: `id, spaceId, archivedAt`.

`transcript` is the JSON text of a list of turns, `attendees` the JSON text of `{attendees, complete}`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| H1 | "Meetings are set up" means a provider is configured. Not set up: `list` answers `{enabled:false, meetings:[]}` without reading; the other three answer 404 "Meetings are unavailable." | R:9-18 |
| H2 | `enabled` for a space: the emulator is always on; else `MEETING_SPACE_IDS` is `*` (all spaces) or names the space; unset means none. | V:23-32; S:80 |
| H3 | `list`: the bot must be in the space and unarchived, else 404 "Bot not found.". | S:102, 721-728 |
| H4 | `list`: the caller's own sessions with this bot in this space; only those without `scheduledFor`, or with `receivedAt` and a status other than `scheduled`; newest `createdAt` first, 50. | S:103-114 |
| H5 | Each: `id, platform, status, createdAt` (ms), `transcriptAvailable` = status is `ready`, `error` only when set. An unknown platform or status in the row is a server error. | S:115-125 |
| H6 | The other three find a session by id, space **and** user; else 404 "Meeting not found.". | S:730-737 |
| H7 | `transcript` and `shareTranscript` need status `ready` and a stored transcript, else 404 "The meeting transcript is unavailable.". | S:226-228, 250-251 |
| H8 | `transcript` answers `turns`, `artifactAvailable`, `attendees`, `attendeesComplete`; the last two are absent when nothing readable is stored. `botId` is not answered. | S:229-245; R:25-29 |
| H9 | `artifactAvailable` is true only when `shareTranscript` is set **and** the artifact row exists. | S:237-244 |
| H10 | A stored transcript that is not JSON or not a list of turns (speaker ≤ 256, start a non-negative integer, text ≤ 32,000) → 503 "This transcript couldn’t be read." (typographic apostrophe); table, column and id are logged. | T:40-56; K:36-40 |
| H11 | Unreadable attendance is only left out, with a warning. Limits: 1,000 people, 100 stays each. A value that cannot be **opened** is an error for both columns. | T:92-107; K:44-63 |
| H12 | `shareTranscript`: sets the flag where id, user, space and `ready` still hold; creates the artifact unless it exists; answers nothing. Sharing twice is fine. | S:248-263 |
| H13 | The artifact: name `Meeting transcript YYYY-MM-DD HH:MM UTC.txt` from `closedAt`, else `createdAt`; `text/plain`; size in bytes; SHA-256 hex of the text; `storageKey` `meeting-transcript:<session id>`; `standalone` true. | T:13-38 |
| H14 | The text: one line per turn, `[m:ss] <speaker>: <text>`, joined by a line break; minutes are not cut at 60, seconds have two digits, milliseconds are cut off. | T:58-62, 87-90 |
| H15 | The bytes of such an artifact are not in file storage: the reader recognises the key prefix, opens the session's transcript and builds the text. | T:7-11; `packages/adapters/src/meetings/meeting-service.postgres.test.ts:101-109` |
| H16 | `deleteTranscript`: not `ready` → nothing happens, success. Else transcript and attendees become null, status `ended`; the artifact row is deleted; with a `recordingId` the job `meeting.work` with action `cleanup` is written for 30 seconds later. | S:265-287 |
| H17 | Signals after the commit: `meetings` always for share and delete of an existing session; `artifacts` too when an artifact was added or removed. | S:262, 284, 755-762 |

## Access

Only the person who sent the bot sees the session, its transcript and its history; other members of the space do not, also not for a shared bot. Once shared, the artifact is visible as any standalone artifact of that bot. A former member gets the general refusal before H6. Nothing here checks H2: a transcript stays readable when meetings are switched off for the space.

## Transactions and order

- Share: one transaction: update with the conditions of H12, then `INSERT … ON CONFLICT DO NOTHING` on `meetingSessionId`. No row updated: no artifact, still success.
- Delete: one transaction: update where id and status `ready`, artifact delete by space and session id, cleanup job through the queue's SQL on the same connection. TS then tries the cleanup at once; here the job does it (MTG-5 adds the direct attempt).
- Job: name `meeting.work`, payload `{sessionId, action}`, replace key `meeting:<id>:cleanup`, queue name `meeting:<id>` (S:50-62). Export the builder as `meeting_work_job(id, action, at, detached)` for MTG-5.

## Build steps

1. `crates/core/src/meeting_transcript.rs`: `transcript_text`, `clock`, `attendees_for_model` (T:65-85, used by MTG-6), `artifact_name`; pure, unit tests.
2. `crates/db/src/meetings.rs`: `Meetings { pool, keys }` with `list`, `find_own`, `transcript`, `share_transcript`, `delete_transcript`, `transcript_bytes(artifact)`; row type without the sealed columns, and a second one with them.
3. `rpc_meetings_pg.rs`: `MeetingsConfig { enabled_spaces: AllSpaces | Set | Off }` read once from the environment at start, dispatch, signals.
4. `artifacts_pg.rs`: before the file read, branch on the key prefix. Keep the artifact's own access conditions in front of it.
5. Mount and allow list.

## Acceptance tests

`bins/api/tests/pg_meeting_history.rs`. Sessions are inserted with the shared sealing functions.

1. List: own sessions newest first, 51 rows give 50, a reservation is absent, a reservation that started is present; `error` only where set. (H4, H5)
2. Transcript with attendees, without, and with unreadable attendance. (H8, H11)
3. Transcript text that is not a list of turns gives the 503 with its exact text; a row sealed under an unknown key gives a server error. (H10)
4. Share twice: one artifact with the exact name, size and hash; `artifactAvailable` true; listeners see both signals. (H9, H12, H13, H17)
5. Download the artifact: the exact text, including a turn after 61 minutes (`[61:05]`). (H14, H15)
6. Delete: transcript gone, status `ended`, artifact gone, one job with the right key; a second delete does nothing. After `restart()` the transcript is still unavailable. (H16) Deleting the bot row of a shared session removes session and artifact.
7. Share and delete at the same moment: never an artifact without a `ready` session. (Transactions)
8. Another member of the same space, owner of the space included: 404 "Meeting not found." on all; `list` is empty. (H6)
9. Other space, outsider, former member, signed out: refused, rows unchanged.
10. Not set up: H1 for all four. Set up but not for this space: `enabled:false`, past meetings still listed. (H1, H2)

## Traps

- "Unreadable" has two meanings: a sealed value that cannot be opened (error) and a readable value of the wrong shape (H10, H11).
- `slice(0, 16)` of the ISO time gives minutes; take it from UTC.
- Artifact size is bytes, not characters.
- The artifact goes with its session by cascade; do not delete it a second time in code. H16 keeps the session, so there the artifact is deleted explicitly.

## Open points

None.
