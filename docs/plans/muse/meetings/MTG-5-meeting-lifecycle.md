# MTG-5 · Sending a bot to a meeting and bringing the transcript back

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases), MTG-3 (repository, job builder), MTG-4 (provider) |
| Grade | **B** (daily limit, outside effects, retries) |
| Size | 2 procedures, 1 web route, job `meeting.work` with 7 actions; about 1,300 new lines |
| Files you may create or edit | create `crates/db/src/meeting_service.rs`, `crates/db/src/meeting_observation.rs`, `crates/db/src/meeting_quota.rs`, `bins/api/src/meeting_webhook.rs`, `bins/worker/src/meetings.rs`, `bins/api/tests/pg_meeting_lifecycle.rs`, `bins/worker/tests/pg_meeting_work.rs`; edit `bins/api/src/rpc_meetings_pg.rs` (the two procedures) and `crates/db/src/meetings.rs` (row loading only) |
| Shared lines | `crates/db/src/lib.rs`: the three modules · `bins/api/src/lib.rs`: `mod meeting_webhook;` · `app.rs`: merge `meeting_webhook::router` when a provider is configured · `pg_procedures.rs`: `meetings/join`, `meetings/leave` · worker `main.rs`: `registry.register("meeting.work", meetings::meeting_work_handler(...))` · worker `lib.rs`: `pub mod meetings;` |
| Mount | `meetings/join` and `leave` are in `bins/api/src/rpc_meetings2.rs`. The webhook path is new. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**S** = `packages/adapters/src/meetings/meeting-service.ts`, **R** = `apps/api/src/meetings/meeting-routes.ts`, **B** = `packages/adapters/src/runs/wakeups/background-job-handlers.ts`.

## Scope

`meetings/join`, `meetings/leave`; `POST /api/meetings/events`; job `meeting.work` with actions join, leave, expire, reconcile, transcript, transcript-check, cleanup; the functions that other areas call when a member leaves or a bot is deleted; the direct cleanup attempt after `deleteTranscript`.

Not in it: calendar reservations (MTG-8, uses the quota and the observation from here), the media page (MTG-18), bot deletion itself.

## Today in Rust

`bins/api/src/rpc_meetings2.rs` holds sample sessions. The worker does not know `meeting.work`. Queue: `rakazo_db::queue::{Job, PgJobQueue}` with `enqueue_after_claim_in` and `CANCEL_JOB_SQL`. Pause check: `crates/db/src/messaging_outbound.rs:254` `space_paused` shows the query.

## Tables

`meeting_sessions` and `artifacts`: MTG-3. `meeting_allowance_uses`: `id, spaceId` text, `countedAt`. `bots`: `id, spaceId, name, archivedAt`. `space_members` with `user.deactivatedAt`.
Sessions and their artifacts are deleted by cascade with the bot, the space and the user, not with a membership. `meeting_allowance_uses` goes only with the space, so it outlives the bot.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| L1 | `join`: input `botId`, `url` 1-2,048, `shareTranscript` optional (false). Order of checks: space enabled (403 "Meetings are unavailable in this Space."), bot (404 "Bot not found."), link (MTG-4 P1), platform offered by the provider (400 "This meeting platform is unavailable."). | S:128-134, 750-753 |
| L2 | `activeKey` = SHA-256 hex of the compact JSON list `[spaceId, botId, platform, meeting key]`. One active session per key. | S:136-138 |
| L3 | Admission runs under the lease `meeting-admission:<space>` (15 s). Held: 409 "A meeting is already being started. Try again.". | S:139-143, 190-192 |
| L4 | Limit 20 per space: counted for the current UTC day **and** for the past 24 hours; either at 20 → 429 "This Space reached its daily meeting limit.". | S:147-159, 821-844 |
| L5 | Counted: sessions without `scheduledFor` by `createdAt`; sessions with it by `scheduledFor`, unless `ended` without ever a `receivedAt`; plus `meeting_allowance_uses.countedAt`. | S:848-866 |
| L6 | The new row: `joining`, provider id, sealed address, `expiresAt` = now + 2 h 5 min. In the same transaction the jobs `join` at +30 s and `expire` at `expiresAt`. | S:160-179 |
| L7 | Unique violation of `meeting_sessions_activeKey_key`, and of no other constraint → 409 "This bot has already been sent to that meeting.". | S:181-189 |
| L8 | After the commit: signal `meetings`, then the join is attempted at once; success cancels the job `join`, unless the work was rescheduled. A failed attempt is logged; the procedure still succeeds. | S:195-196, 711-719 |
| L9 | `leave`: own session (MTG-3 H6). Closed, processing, ready or ended → success, nothing done. Another provider's session → 503 "Remove the bot from the meeting directly.". | S:199-204 |
| L10 | `leave`: status `leaving` where still open, job `leave` at +30 s in the same transaction, signal, direct attempt. | S:205-221 |
| L11 | All work on a session runs under the lease `meeting-work:<id>` (60 s) with a deadline of 25 s. A job that finds the lease held fails and is retried by the queue. | S:397-404 |
| L12 | Work on a missing row uses `payload.detached` of the same provider: read the bot, remove it unless it already left or never got in, delete its recording, delete the named recording. Without `detached`: done. | S:409-429 |
| L13 | Join work does nothing unless the row is `joining`, open, without `externalId`. Past `expiresAt`: failed with "The bot couldn’t join the meeting.". | S:456-460 |
| L14 | Never two bots: `requestedAt` is stored before the call. Found set by a later attempt, the provider is searched by session id; nothing found → error, retried; found → observed. | S:461-467, 483-489 |
| L15 | Before the call: bot unarchived, address readable, owner still an active member; else failed as L13. Name shown: first 88 characters of the bot's name + " · Rakazo". | S:468-481, 904-907 |
| L16 | Refused for good → failed. Refused with a delay → `requestedAt` null and job `join` after the delay, in one transaction; the caller must not cancel that job. Any other error → retried by L14. | S:502-518 |
| L17 | The row is gone after a successful join: write the detached `expire` job first, remove the bot, cancel the job. | S:494-501 |
| L18 | Leave and expire work: closed → done. No `externalId`: search if requested; found → observe, then remove; not found and not expired → error, retried; else finish as `ended` when leaving, otherwise `failed`. | S:522-538 |
| L19 | With `externalId`: status `leaving` unless failed or already left, then the provider's leave. An answer is observed and a resulting transcript step runs at once; no answer → job `reconcile` at +30 s. | S:539-561 |
| L20 | Reconcile: nothing without `externalId` or when joined, ready, ended. The provider does not know the bot → `ended`. | S:564-573 |
| L21 | Transcript work needs `processing` and a recording. The owner is no longer an active member → delete the recording, `ended`. | S:575-583 |
| L22 | Not ready: keep the transcript id and write `transcript-check` at +15 min (only when none was stored). `transcript-check` that is still not ready → failed with "The meeting transcript couldn’t be created.". | S:584-606 |
| L23 | Ready: download turns and attendance (attendance has 8 s and may fail without failing the import), then one transaction: `ready`, sealed transcript and attendees, error cleared, artifact when shared, job `cleanup` at +30 s with `detached`. Then delete the recording and cancel the job. | S:607-648 |
| L24 | Cleanup: delete the recording at the provider, then clear `recordingId` if unchanged. | S:650-657 |
| L25 | Observation: row lock; another provider or another `externalId` → ignored; older than `receivedAt` and without a recording → ignored. Otherwise the transition of S:765-817. | S:659-701, 765-817 |
| L26 | The first observation stores `externalId`, clears the address, and rewrites the `expire` job with `detached`. A first one that is joining, waiting or without status → `reconcile` at +4 min; processing without a recording on an open row → +2 min. Each follow-up action gets its job at +30 s. | S:673-694 |
| L27 | Error texts: admission "The bot wasn’t admitted to the meeting.", capture "The bot didn’t receive permission to capture the meeting.", transcript, join as above. | S:43-48 |
| L28 | Finish: only where status and `closedAt` are unchanged; sets `closedAt`, clears `activeKey` and the address. | S:703-709 |
| L29 | Webhook: body over 128 KiB 413; not valid 401; else 204, also for ignored events and unknown bots. No session, no cookie. | R:54-63 |
| L30 | A webhook finds the row by provider and `externalId`, else by the session id it names when the row has no `externalId` and is scheduled, joining, waiting, leaving, or failed after a request. | S:293-315 |
| L31 | The owner of an open session is no longer a member → all their open sessions in the space become `leaving` with a `leave` job each, and are attempted. | S:316-348 |
| L32 | Bot deletion calls `record_bot_retirements(tx, space, bot)` inside its transaction: keeps the counted uses (from the start of the previous UTC day; older ones are deleted) and writes a detached `expire` job for every session with an open bot or a recording. After its commit it calls `retire(jobs)`. | S:350-395, 872-902 |
| L33 | A paused space holds the job (the queue's usual hold), except `leave`, `expire`, `cleanup`. No provider configured → again in 60 s, never dropped. | B:100, 472-483 |

## Access

Any member may send any unarchived bot of the space; the session belongs to the sender. Only the sender may take it out. The webhook is trusted by its signature only. Every job reads the membership again (L15, L21).

## Transactions and order

- Admission: lease → transaction: both counts, insert, two jobs → commit → release → provider call. No transaction is open during any provider call.
- Observation and its jobs: one transaction, row lock first. Jobs use `enqueue_after_claim_in`, because the same key may be claimed by the running job.
- Direct attempts run in the API process; a crash leaves the +30 s job.

## Build steps

1. `meeting_quota.rs`: both counts and `keep_deleted_bot_meetings_counted`.
2. `meeting_observation.rs`: `next_observation(row, event) -> Transition`, pure, with a table of unit tests for every branch of S:765-817.
3. `meeting_service.rs`: `MeetingService { meetings, queue, provider: Option<Arc<dyn MeetingProvider>>, spaces, media, notify }` with `join, leave, work, accept, stop_for_departed_member, record_bot_retirements, retire`.
4. Handlers, webhook route, worker job. Check: no path reaches `Meetings2Store` in PostgreSQL mode.

## Acceptance tests

A fake provider records calls and can fail, delay or lose an answer.

1. Join with the emulator: `joined`; leave: `ready` with transcript; both jobs gone; after `restart()` unchanged. (L6, L8, L19, L23)
2. The same bot and meeting twice, also at the same time: one session, one 409. (L2, L3, L7)
3. 20 today; 20 across midnight; a reservation that ended unseen does not count; a deleted bot's use counts. (L4, L5, L32)
4. The answer to the join is lost: the second attempt searches and does not create again. (L14)
5. Refused for good; refused with a delay: job `join` is at the new time and was not cancelled. (L16)
6. Bot deleted during the join call: the provider is told to remove it. (L17)
7. Observations in every order: late `joined` after `processing`, failure after the recording, a second `externalId`. (L25, L26)
8. Transcript not ready, then ready; never ready. (L22)
9. The owner leaves the space during the call; before the import. (L21, L31)
10. Attendance fails: transcript without attendees. (L23)
11. Webhook: 413, 401, ignored, unknown bot, claimed by session id. (L29, L30)
12. Paused space: `transcript` is held, `leave` runs. No provider: retried in 60 s. (L33)
13. Leave by another member: 404, unchanged; former member, other space, signed out: refused.
14. Two workers on one session: one runs. (L11)

## Traps

- `ENQUEUE_JOB_SQL` skips a key that is claimed right now. Rescheduling from inside the running job needs the after-claim form, otherwise the new time is lost.
- L32 must run **before** the bot row is deleted: the cascade removes the sessions it reads. Tests 3 and 6 call it, then delete the bot row, and expect no session row.
- The order of L8: cancel only after the work succeeded and was not rescheduled.
- `detached` in a job payload carries provider ids, never the meeting address.
- 88 and the shown name count UTF-16 units; do not split a pair.

## Open points

- Whoever implements leaving or removing a member and deleting a bot must call L31 and L32. Until those packages do, the webhook and the job conditions still stop the bot.
