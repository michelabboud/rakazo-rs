# MTG-4 · Meeting links, the meeting provider and its grants

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the example area only |
| Grade | **B** |
| Size | no procedure; provider client, emulator, configuration, signatures; about 1,200 new lines |
| Files you may create or edit | create `crates/core/src/meetings.rs` (types and trait), `crates/core/src/meeting_links.rs`, `crates/adapters/src/meetings/{mod.rs,recall.rs,recall_attendance.rs,emulator.rs,config.rs,media_grant.rs}`, `crates/adapters/tests/meeting_provider.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod meetings;` `pub mod meeting_links;` · `crates/adapters/src/lib.rs`: `pub mod meetings;` |

**P** = `packages/adapters/src/providers/meeting/recall/recall-meeting.ts`, **G** = `packages/adapters/src/meetings/meeting-media-grant.ts`, **V** = `packages/adapters/src/meetings/meeting-provider.ts`, **CF** = `packages/adapters/src/providers/meeting/recall/configuration.ts`, **I** = `packages/adapter-kit/src/meetings.ts`.

## Scope

The interface `MeetingProvider`, the Recall client, the local emulator, the choice by environment, the verification of the provider's webhook, the parsing of meeting links, and the signed address of the bot's media page.

Not in it: rows, jobs and procedures (MTG-5), the calendar provider (MTG-7), the media page (MTG-18).

## Today in Rust

- `bins/api/src/rpc_meetings2.rs:186` `parse_meeting_url`: move its logic to `crates/core/src/meeting_links.rs` and compare it with the vectors below; memory mode keeps calling it.
- `rpc_meetings2.rs:326-418`: offline stand-ins. They stay for memory mode.
- `crates/adapters/src/voice_providers.rs:default_http_client` shows the client settings (no redirects). `hmac`, `sha2`, `base64` are in the workspace.

## Tables

None.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| P1 | Link parsing accepts Zoom, Google Meet and Teams addresses and returns platform, canonical address and a key for "the same meeting"; else 400 "Enter a valid Zoom, Google Meet, or Microsoft Teams link.". | `packages/adapters/src/meetings/meeting-link.ts:11-20`; `packages/adapters/src/providers/meeting/{google-meet-link.ts:1-10,zoom-link.ts:1-11,microsoft-teams-link.ts:1-22}` |
| P2 | Vectors: take every case of the two TS tests. | `packages/adapters/src/meetings/meeting-link.test.ts:6-35`; `meeting-conformance.test.ts:330-404` |
| P3 | Choice: `MEETING_PROVIDER` empty → none; `emulator` → refused when `NODE_ENV` is `production`; `recall`; else start-up error "Unknown meeting provider". | V:8-20 |
| P4 | Recall needs `MEETING_API_KEY`, `MEETING_WEBHOOK_SECRET` starting with `whsec_`, `MEETING_REGION` one of us-east-1, us-west-2, eu-central-1, ap-northeast-1, and `MEETING_WEBHOOK_SIGNATURE` `webhook` (default) or `svix`; else one start-up error. Origin `https://<region>.recall.ai`. | CF:3-18 |
| P5 | Every call: `/api/v1/<path>`, header `Authorization: Token …`, JSON, redirects refused. Answers are read up to 2 MiB, downloads up to 8 MiB. Not 2xx: error with the status only. A body of another shape: "Meeting provider returned an unexpected response". | P:385-429 |
| P6 | `join`: `POST bot/` with the body of P7. 400, 401, 403, 404, 422: refused for good. 429, 507: refused, retry after `Retry-After` or 30 s. Other failures are errors after which a bot may exist. | P:153-165 |
| P7 | Body: address, bot name (100 characters), `metadata.meetingSessionId`, the notice to everyone on joining (with the second sentence when live voice is on), the media page as camera with `web_4_core`, audio only, 24 hours retention, bot audio included for live voice, and the six leave timeouts 180, 180, 15 after 30, 30, 7,200. | P:95-129 |
| P8 | `find(session)`: `GET bot/?metadata__meetingSessionId=…`; only a result whose metadata equals the id counts. | P:167-176 |
| P9 | `get`: 404 → none. An observation takes the last status change; a finished recording makes it `processing` with the recording's id; without status changes: code `ready`, time 0. | P:178-185, 370-383 |
| P10 | Status codes map as listed in the TS table; an unknown code gives an observation without a status. A sub code that contains `waiting_room` makes `fatal` and `call_ended` an admission failure. | P:453-483 |
| P11 | `leave`: 2xx → nothing known yet. 400 or 404 → read the bot: gone → `ended` now; ended, processing or failed → that; refusal code `cannot_command_completed_bot` → nothing known yet; else an error that names only the normalised refusal and status. Other statuses → error. The refusal body is read up to 8 KiB. | P:187-217, 432-451 |
| P12 | `request_transcript`: a transcript of the recording that is `done`, else one `processing`, is reused; else create one (automatic language, separate streams when available). | P:219-240 |
| P13 | `transcript_ready`: 404 → false; else status is `done`. | P:242-249 |
| P14 | `download_transcript`: words trimmed and joined by a space, empty ones dropped; speaker id 2147483647 is the bot itself (its own name if given); "Unknown speaker"; speaker ≤ 256, text ≤ 32,000 characters; start in ms, rounded; sorted by start, stable. | P:251-283 |
| P15 | Downloads only from `https`, without user or password, from hosts ending in `.amazonaws.com` or `.recall.ai`. No authorization header is sent there. | P:399-412 |
| P16 | `download_attendees`: polls every second, at most 6 s, for the finished list; none → nothing. Joins and leaves per participant id; first event a leave → from 0; the bot's own seat is the earliest one with the bot's name; unnamed or unlisted people and people without events make it incomplete; 100 stays, 1,000 people; order by first join. | P:285-316, 511-577 |
| P17 | `delete_recording`: 404 counts as done. | P:318-324 |
| P18 | Webhook signature: headers `<prefix>-id`, `-timestamp`, `-signature`; timestamp digits only and within 300 s; key = base64 after `whsec_`, at least 16 bytes; HMAC-SHA256 over `<id>.<timestamp>.<body>`; any `v1,` entry that matches in constant time. | P:485-504 |
| P19 | Webhook content: a bad body → invalid. Without `bot` or inner `data` → ignored. `recording.done`, `transcript.done` → processing with ids; `recording.failed`, `transcript.failed` → failed (capture, transcript); `bot.*` → P10; else ignored. | P:326-368 |
| P20 | Emulator: exactly the fixed answers of the TS file; its webhook check always says invalid. | `packages/adapters/src/providers/meeting/emulator/meeting-emulator.ts:3-70` |
| P21 | Media: `MEETING_PUBLIC_ORIGIN` empty → no media page; must be an https origin without path: "MEETING_PUBLIC_ORIGIN must be a public HTTPS origin". `MEETING_LIVE_VOICE` is on only for `true`. | G:25-36 |
| P22 | Signing key `MEETING_SIGNING_KEY`: required in production, must differ from `BETTER_AUTH_SECRET` and `ENCRYPTION_KEY`, with the two messages of TS; a fixed development value otherwise. | `packages/core/src/node/secrets-guard.ts:180-188` |
| P23 | Address: `<origin>/api/meetings/media#<session>.<expiry ms>.<voice or camera>.<signature>`; signature = base64url HMAC-SHA256 of `meeting-media/v2`, a zero byte, and the grant. | G:5-23 |

## Access

Not applicable. The grant gives one browser page the right to one session until its expiry; MTG-18 checks it.

## Transactions and order

None. Every method takes a deadline or a cancellation signal from the caller and stops when it fires.

## Build steps

1. `crates/core/src/meetings.rs`: `MeetingJoinRequest`, `MeetingObservation` (status and error as enums), `MeetingJoinError { Rejected { retry_after }, Other }`, and `pub trait MeetingProvider: Send + Sync` with boxed futures and the methods of I:30-62, so that `rakazo-db` can call it without knowing the adapters.
2. `meeting_links.rs` with P1 and P2 as tests.
3. `recall.rs`: client with an injectable base address for tests; request body as a pure function; status table as a pure function.
4. `recall_attendance.rs`: pure.
5. `emulator.rs`, `media_grant.rs`, `config.rs` (`pub fn configured_meeting_provider(env) -> Result<Option<Arc<dyn MeetingProvider>>, String>`, `configured_meeting_spaces(env)`, `configured_meeting_media(env)`).

## Acceptance tests

`crates/adapters/tests/meeting_provider.rs`, provider replaced by a loopback server.

1. P2's vectors. 2. P4 and P3 with each value missing or wrong; no value appears in the message.
3. Request bodies with and without media page, with and without live voice, compared as JSON. (P7)
4. Join: each status of P6, `Retry-After` in seconds and as a date. (P6)
5. `find` ignores a result with another session id. (P8)
6. Every status code of P10, with and without the sub code.
7. Leave: 200; 400 with each refusal code and follow-up status; 404 then 404. (P11)
8. Transcript: reuse done, reuse processing, create. Turns with empty words, the bot's speaker id, missing start. (P12-P14)
9. A download link with http, with a user name, or on another host is refused before a request is sent. (P15)
10. Attendance: late join, two people with one name, rejoin, leave first, unnamed person, the bot's seat among equal names. (P16; vectors in `meeting-conformance.test.ts`)
11. Signature: valid, changed body, 301 s old, short key, several entries, wrong prefix. (P18)
12. Each event of P19.
13. Media address: fixed input gives a fixed address computed with Node's crypto; write the vector into the test. (P21-P23)
14. A server that never answers: the call ends at the caller's deadline. An answer over the limit is an error.

## Traps

- `slice(0, n)` in TS counts UTF-16 units. Cut without splitting a pair and never exceed the limit.
- `words[0]` in P14 is the first word of the row, also when it is empty.
- The query value in P8 and P12 must be encoded.
- Errors must not contain the meeting address, the key or the provider's body.

## Open points

- Provider behaviour against the live service cannot be tested here. The coordinator runs one real join before the area is released.
